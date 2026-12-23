//! WinDivert router: owns the NETWORK-layer handles and their threads and
//! applies [`logic`] to every captured packet.
//!
//! Threads (per handle generation):
//! - `divert-out`: batch-receives outbound packets from the default link's
//!   address, decides under the flow-table lock (one lookup per packet),
//!   batch-reinjects. Unknown TCP SYN / unknown UDP go to the pending queue.
//! - `divert-hold`: wakes every 2 ms while the pending queue is non-empty and
//!   releases packets whose route arrived or whose 15 ms ran out. Sleeps on a
//!   condvar when the queue is empty.
//! - `divert-in`: batch-receives inbound packets to non-default links'
//!   addresses and maps replies of redirected flows back. Also sees the DNS
//!   answers about Steam's cache ([`dns`]).
//!
//! # Lock order (the only one; every path follows it)
//!
//! `Router` state → pending queue → `Shared::flows` → `Shared::links`.
//!
//! - Packet threads never take the router state. They take pending → flows →
//!   links: [`decide_outbound`], `PendingBox::release`, inbound takes flows →
//!   links. The engine takes flows alone, or links alone (write).
//! - `update_filters`/`reopen`/`stop_all` hold the state lock and take links
//!   only briefly, never flows or pending (worker threads take those). They
//!   never join a thread while holding it: replaced workers are taken out
//!   and stopped after the lock is released.
//! - The engine's set of pinned IPv6 addresses (shared with the link
//!   monitor) is never held together with any other lock.
//! - Leaf locks, never held while taking another: the fail-open's internals,
//!   the watchdog list, the log file. A non-packet thread holds the two the
//!   watchdog takes (fail-open handle list, watchdog list) only at the
//!   watchdog's priority ([`at_ceiling`]), so packet threads cannot preempt
//!   it there and stall a trip. The trip reason is lock-free.
//! - **No lock guard may outlive its statement into a `match`/`if let` arm**:
//!   bind the value first (`let c = classify(&mut shared.flows(), ..);`).
//!   A flows guard living through a match once made the hold arm lock flows a
//!   second time and froze all outbound traffic. Clippy's
//!   `significant_drop_in_scrutinee` (deny) / `significant_drop_tightening`
//!   are on.
//! - Held packets are sent with no lock held.
//!
//! # No unbounded waits on stop, drop or swap paths
//!
//! Every join has a deadline ([`crate::deadline`]) and every lock taken on
//! those paths is tried with one. A worker thread still running at its
//! deadline is detached and the router fails open. The engine never takes a
//! router-internal lock at all (it shares only `flows` and `links`, and
//! takes those with deadlines too).
//!
//! # Handles
//!
//! A handle is closed only by its last owner (`Arc<Handle>` drop), so no
//! thread can pass a closed (possibly reused) HANDLE value to the driver.
//! Stopping is a shutdown, never a close:
//! - normal stop: `WinDivertShutdown(RECV)`; the receive thread drains what
//!   was queued and reinjects it, the hold thread flushes, the threads end,
//!   the last `Arc` closes the handle;
//! - fail-open: `WinDivertShutdown(BOTH)` on every handle at once. A handle
//!   a stuck thread still owns is leaked (shut down, so it diverts nothing)
//!   until that thread ends or the process exits.
//!
//! If the process dies, Windows closes the handles.
//!
//! Fail-open: every router thread carries a [`ThreadGuard`]. If a thread
//! ends without a requested stop (an error, an unexpected end of data, or a
//! panic), or a stop/swap times out, the router trips: every NETWORK handle
//! is shut down at once (the driver stops diverting, traffic flows as if
//! LanControl were not running), then a `divert-failopen` thread stops the
//! workers with deadlines. A tripped router never reopens handles;
//! [`Router::failure`] reports why.
//!
//! Watchdog: each router thread marks itself busy while it processes a
//! batch (or releases held packets); its log lines are deferred until the
//! batch is done, so file I/O is never inside the measured window. A
//! `divert-watchdog` thread trips the fail-open if any thread stays busy
//! longer than [`STUCK_AFTER`] (a deadlock or a hang with packets waiting).
//! The fail-open path takes no pending/flows lock and only tries the state
//! lock. The watchdog runs at `THREAD_PRIORITY_TIME_CRITICAL`, above the
//! packet threads (`THREAD_PRIORITY_HIGHEST`), so a spinning packet thread
//! cannot delay it; a trip shuts every handle down before it writes a log
//! line. The watchdog keeps running until a router drop has stopped the
//! workers.

pub mod dns;
pub mod logic;
pub mod socket;
#[cfg(feature = "stall-test")]
pub mod stall;

use crate::flow::FlowTable;
use crate::links::{Link, LinkId};
use crate::net::FiveTuple;
use crate::packet::outbound_tuple;
use crate::{deadline, log_error, log_info, log_warn};
use logic::{Action, Admit, Outbound, Pending, classify_outbound, on_inbound};
use std::cell::RefCell;
use std::ffi::CString;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windivert_sys::address::WINDIVERT_ADDRESS;
use windivert_sys::{ChecksumFlags, WinDivertFlags, WinDivertLayer, WinDivertShutdownMode};
use windivert_win::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{THREAD_PRIORITY, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL};

/// State shared by the engine and the router threads.
pub struct Shared {
    pub flows: Mutex<FlowTable>,
    pub links: RwLock<Vec<Link>>,
    /// A rule sends Steam out another link than the default: see [`dns`].
    pub steam_leaves_default: AtomicBool,
    /// Ports that the filters name.
    pub ports: Mutex<Ports>,
}

/// Ports of sockets whose flows were switched.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ports {
    /// [`FlowTable::held_ports`]
    pub held: Vec<u16>,
    /// [`FlowTable::left_ports`]
    pub left: Vec<u16>,
}

impl Shared {
    pub fn new(links: Vec<Link>) -> Shared {
        Shared { flows: Mutex::new(FlowTable::new()), links: RwLock::new(links), steam_leaves_default: AtomicBool::new(false), ports: Mutex::default() }
    }

    fn flows(&self) -> MutexGuard<'_, FlowTable> {
        self.flows.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn links(&self) -> RwLockReadGuard<'_, Vec<Link>> {
        self.links.read().unwrap_or_else(|e| e.into_inner())
    }

    fn if_index_of(&self, id: &LinkId) -> Option<u32> {
        self.links().iter().find(|l| &l.id == id).map(|l| l.if_index)
    }
}

#[derive(Debug)]
pub enum DivertError {
    /// `WinDivertOpen` failed for this filter.
    Open { filter: String, source: io::Error },
    /// A router thread could not be started.
    Spawn(io::Error),
    /// The router failed open earlier and no longer opens handles.
    Tripped(String),
}

/// The app loads WinDivert.dll only when it is used (see build.rs), and would
/// end there if that failed; so it is loaded here first. Only from the folder
/// LanControl is in.
fn load_library() -> io::Result<()> {
    use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LoadLibraryExW};
    // SAFETY: a static string. The library is never unloaded.
    unsafe { LoadLibraryExW(windows::core::w!("WinDivert.dll"), None, LOAD_LIBRARY_SEARCH_APPLICATION_DIR) }
        .map(|_| ())
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))
}

/// What to do about a failed `WinDivertOpen`, if known.
fn open_hint(source: &io::Error) -> &'static str {
    match source.raw_os_error() {
        Some(5) => " (access denied: run as administrator)",
        Some(2 | 577 | 1275) => " (driver problem: WinDivert64.sys must sit next to the exe and be loadable)",
        Some(87) => " (invalid filter or parameter)",
        _ => "",
    }
}

impl DivertError {
    /// The error without the packet filter, which can be many lines long and
    /// is full of addresses.
    pub fn for_user(&self) -> String {
        match self {
            DivertError::Open { source, .. } => format!("cannot open WinDivert handle: {source}{}", open_hint(source)),
            _ => self.to_string(),
        }
    }
}

impl fmt::Display for DivertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DivertError::Open { filter, source } => {
                write!(f, "cannot open WinDivert handle (filter: {filter}): {source}{}", open_hint(source))
            }
            DivertError::Spawn(e) => write!(f, "cannot start router thread: {e}"),
            DivertError::Tripped(why) => write!(f, "routing was stopped after an internal error ({why})"),
        }
    }
}

impl std::error::Error for DivertError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DivertError::Open { source, .. } | DivertError::Spawn(source) => Some(source),
            DivertError::Tripped(_) => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Raw handle: a thin wrapper over windivert-sys. The `windivert` crate's
// wrapper cannot be shut down from another thread while a recv blocks
// (`shutdown`/`close` take `&mut self`) and never closes on drop.

/// Default packets per receive/send call.
pub const BATCH: usize = 16;
const MTU_MAX: usize = windivert_sys::WINDIVERT_MTU_MAX as usize;
const ADDR_SIZE: usize = std::mem::size_of::<WINDIVERT_ADDRESS>();
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const ERROR_NO_DATA: i32 = 232;
/// A router thread busy this long with one batch is considered stuck.
pub const STUCK_AFTER: Duration = Duration::from_secs(1);
const WATCH_EVERY: Duration = Duration::from_millis(100);
/// After a trip, how long workers get to exit before handles are force-closed.
pub const FAIL_GRACE: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(2);
/// The idle hold thread re-checks its stop flag this often.
const HOLD_POLL: Duration = Duration::from_millis(50);
/// How long a stop waits for a worker's threads before leaving them behind.
pub const STOP_WAIT: Duration = Duration::from_secs(1);
/// How long a stop/swap waits for the router state lock.
const STATE_WAIT: Duration = Duration::from_secs(1);
/// How long a router drop waits for the watchdog thread to end.
const WATCHDOG_JOIN: Duration = Duration::from_millis(500);

/// A WinDivert handle. It is closed only when the last owner drops it (the
/// threads using it hold `Arc`s), so no thread can ever pass a closed (and
/// possibly reused) HANDLE value to the driver. To stop it early it is shut
/// down instead; a handle a stuck thread still owns is leaked until that
/// thread ends (or the process exits).
pub(crate) struct Handle {
    raw: HANDLE,
    /// Layer and filter, for the log.
    desc: String,
}

impl Handle {
    pub(crate) fn open(
        filter: &str,
        layer: WinDivertLayer,
        flags: WinDivertFlags,
        priority: i16,
    ) -> Result<Handle, DivertError> {
        let err = |source| DivertError::Open { filter: filter.to_string(), source };
        let c = CString::new(filter)
            .map_err(|_| err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in filter")))?;
        let desc = format!("{layer:?} prio {priority} \"{filter}\"");
        load_library().map_err(|e| {
            log_error!("WinDivert.dll could not be loaded: {e}");
            err(e)
        })?;
        // SAFETY: valid NUL-terminated filter string; plain FFI call.
        let h = unsafe { windivert_sys::WinDivertOpen(c.as_ptr(), layer, priority, flags) };
        if h.is_invalid() {
            let e = io::Error::last_os_error();
            log_error!("handle open FAILED: {desc}: {e}");
            return Err(err(e));
        }
        log_info!("handle open {:#x}: {desc}", h.0);
        Ok(Handle { raw: h, desc })
    }

    /// Blocking batch receive. Returns (bytes in `buf`, number of packets).
    fn recv_batch(&self, buf: &mut [u8], addrs: &mut [WINDIVERT_ADDRESS]) -> io::Result<(usize, usize)> {
        let mut recv_len = 0u32;
        let mut addr_len = (addrs.len() * ADDR_SIZE) as u32;
        // SAFETY: buffers are valid for the lengths passed; no OVERLAPPED.
        let ok = unsafe {
            windivert_sys::WinDivertRecvEx(
                self.raw,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut recv_len,
                0,
                addrs.as_mut_ptr(),
                &mut addr_len,
                std::ptr::null_mut(),
            )
        };
        if !ok.as_bool() {
            return Err(io::Error::last_os_error());
        }
        Ok((recv_len as usize, addr_len as usize / ADDR_SIZE))
    }

    /// Blocking receive of one event without packet data (SOCKET layer).
    pub(crate) fn recv_event(&self, addr: &mut WINDIVERT_ADDRESS) -> io::Result<()> {
        // SAFETY: NULL packet buffer is allowed for the SOCKET layer.
        let ok = unsafe {
            windivert_sys::WinDivertRecv(self.raw, std::ptr::null_mut(), 0, std::ptr::null_mut(), addr)
        };
        if ok.as_bool() { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    fn send_batch(&self, buf: &[u8], addrs: &[WINDIVERT_ADDRESS]) -> io::Result<()> {
        if addrs.is_empty() {
            return Ok(());
        }
        // SAFETY: `buf` holds `addrs.len()` packets back to back.
        let ok = unsafe {
            windivert_sys::WinDivertSendEx(
                self.raw,
                buf.as_ptr().cast(),
                buf.len() as u32,
                std::ptr::null_mut(),
                0,
                addrs.as_ptr(),
                (addrs.len() * ADDR_SIZE) as u32,
                std::ptr::null_mut(),
            )
        };
        if ok.as_bool() { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    fn send_one(&self, pkt: &[u8], addr: &WINDIVERT_ADDRESS) -> io::Result<()> {
        // SAFETY: valid packet buffer and address.
        let ok = unsafe {
            windivert_sys::WinDivertSend(self.raw, pkt.as_ptr().cast(), pkt.len() as u32, std::ptr::null_mut(), addr)
        };
        if ok.as_bool() { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Stop queueing new packets; a blocked recv returns once the queue is
    /// drained (`ERROR_NO_DATA`). Sends still work, so the queue drains into
    /// the network. Safe to call more than once.
    pub(crate) fn shutdown_recv(&self) {
        self.shutdown(WinDivertShutdownMode::Recv);
    }

    /// Fail-open stop: no new packets are queued and none can be injected.
    /// Packets already queued for this handle are lost (TCP retransmits).
    fn shutdown_both(&self) {
        self.shutdown(WinDivertShutdownMode::Both);
    }

    fn shutdown(&self, how: WinDivertShutdownMode) {
        // SAFETY: the handle is open: it is only closed in Drop, when no
        // other reference to it exists.
        let ok = unsafe { windivert_sys::WinDivertShutdown(self.raw, how) };
        if !ok.as_bool() {
            log_warn!("handle shutdown({how:?}) failed {:#x}: {}", self.raw.0, io::Error::last_os_error());
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: last owner; nobody else can use the HANDLE any more.
        let ok = unsafe { windivert_sys::WinDivertClose(self.raw) };
        if ok.as_bool() {
            log_info!("handle close {:#x}: {}", self.raw.0, self.desc);
        } else {
            log_error!("handle close FAILED {:#x}: {}: {}", self.raw.0, self.desc, io::Error::last_os_error());
        }
    }
}

/// Full IP/TCP/UDP checksum recompute (needed after a rewrite: outbound
/// packets often carry offloaded, unfilled checksums).
fn calc_checksums(pkt: &mut [u8], addr: &mut WINDIVERT_ADDRESS) {
    // SAFETY: valid packet buffer and address; helper does not touch the driver.
    unsafe {
        windivert_sys::WinDivertHelperCalcChecksums(pkt.as_mut_ptr().cast(), pkt.len() as u32, addr, ChecksumFlags::new());
    }
}

fn net_if(addr: &WINDIVERT_ADDRESS) -> (u32, u32) {
    // SAFETY: NETWORK-layer address; the Network union member is the live one.
    let n = unsafe { addr.union_field.Network };
    (n.interface_id, n.subinterface_id)
}

fn set_net_if(addr: &mut WINDIVERT_ADDRESS, if_index: u32, sub: u32) {
    // Writing a union field is safe; the Network member is the live one here.
    addr.union_field.Network.interface_id = if_index;
    addr.union_field.Network.subinterface_id = sub;
}

/// Length of the IP packet at the start of `buf` (batch receives put packets
/// back to back).
fn ip_packet_len(buf: &[u8]) -> Option<usize> {
    let len = match buf.first()? >> 4 {
        4 if buf.len() >= 20 => usize::from(u16::from_be_bytes([buf[2], buf[3]])),
        6 if buf.len() >= 40 => 40 + usize::from(u16::from_be_bytes([buf[4], buf[5]])),
        _ => return None,
    };
    (len >= 20 && len <= buf.len()).then_some(len)
}

/// Splits a batch receive (`n` packets back to back in `data`) into packet
/// lengths. Every packet but the last is delimited by its IP length field;
/// the last one gets all remaining bytes (the driver's own count, so a
/// single-packet receive is always exact). If a packet before the last has
/// an unusable length (e.g. 0, as large-send packets can carry), it and the
/// rest cannot be delimited: fewer than `n` lengths are returned.
pub(crate) fn split_batch(data: &[u8], n: usize) -> Vec<usize> {
    let mut lens = Vec::with_capacity(n);
    let mut off = 0;
    for i in 0..n {
        let rest = &data[off..];
        let len = if i + 1 == n {
            if rest.is_empty() {
                break;
            }
            rest.len()
        } else {
            match ip_packet_len(rest) {
                Some(len) => len,
                None => break,
            }
        };
        lens.push(len);
        off += len;
    }
    lens
}

/// Microseconds since a WinDivert timestamp (a `QueryPerformanceCounter`
/// value taken when the packet was captured): time spent queued.
fn queued_us(timestamp: i64) -> u64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out pointer.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    });
    let mut now = 0i64;
    // SAFETY: valid out pointer.
    let _ = unsafe { QueryPerformanceCounter(&mut now) };
    let d = now.saturating_sub(timestamp);
    if d <= 0 { 0 } else { (d as u128 * 1_000_000 / freq as u128) as u64 }
}

/// When the driver took a WinDivert timestamp, as an `Instant`. `Instant::now`
/// is read before the counter, so the result errs early, never late (the
/// engine relies on that; see `EngineCore::on_socket_event`).
/// A missing timestamp (0) is dated [`NO_TIMESTAMP_AGE`] back: the connect
/// time is unknown, so the event is handled as a late one (its flow stays
/// Default) rather than given the receive time, which could be after the
/// flow's first packet and let it switch route mid-life.
pub(crate) fn captured_at(timestamp: i64) -> Instant {
    let now = Instant::now();
    if timestamp <= 0 {
        return instant_before(now, NO_TIMESTAMP_AGE);
    }
    instant_before(now, Duration::from_micros(queued_us(timestamp)))
}

/// How old an event without a driver timestamp is taken to be: past the
/// engine's late-event limit (1 s), so it never leads to a redirect.
pub(crate) const NO_TIMESTAMP_AGE: Duration = Duration::from_secs(60);

/// `now - age`, or `now` if that is not representable.
fn instant_before(now: Instant, age: Duration) -> Instant {
    now.checked_sub(age).unwrap_or(now)
}

// ---------------------------------------------------------------------------
// Counters (logged every 10 s by the owner).

#[derive(Default)]
struct DirStats {
    pkts: AtomicU64,
    batches: AtomicU64,
    max_batch: AtomicU64,
    max_len: AtomicU64,
    max_queued_us: AtomicU64,
    split_lost: AtomicU64,
    /// Packets that could not be sent (each is lost; TCP retransmits).
    send_errors: AtomicU64,
    /// Batch sends that failed and were redone packet by packet.
    batch_errors: AtomicU64,
}

#[derive(Default)]
struct Stats {
    out: DirStats,
    inb: DirStats,
    passed: AtomicU64,
    rewritten: AtomicU64,
    held: AtomicU64,
    released: AtomicU64,
    timed_out: AtomicU64,
    max_held: AtomicU64,
    /// Outbound packets of redirected flows dropped because they could not
    /// be rewritten (never sent out the default link unchanged).
    dropped: AtomicU64,
    in_rewritten: AtomicU64,
    /// Replies of redirected flows dropped because they could not be restored.
    in_dropped: AtomicU64,
    /// DNS answers changed by [`dns::hide_provider_cache`].
    cache_hidden: AtomicU64,
}

/// Router counters since the previous [`Router::take_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub out_pkts: u64,
    pub out_batches: u64,
    pub out_max_batch: u64,
    pub out_max_len: u64,
    pub out_max_queued_us: u64,
    pub out_split_lost: u64,
    pub out_send_errors: u64,
    pub out_batch_errors: u64,
    pub passed: u64,
    pub rewritten: u64,
    pub held: u64,
    pub released: u64,
    pub timed_out: u64,
    pub max_held: u64,
    pub dropped: u64,
    pub in_pkts: u64,
    pub in_rewritten: u64,
    pub in_dropped: u64,
    pub cache_hidden: u64,
    pub in_max_len: u64,
    pub in_max_queued_us: u64,
    pub in_split_lost: u64,
    pub in_send_errors: u64,
    pub in_batch_errors: u64,
}

impl fmt::Display for StatsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "out: pkts={} batches={} max_batch={} max_len={} max_queued={}us passed={} rewritten={} \
             held={} released={} timed_out={} max_held={} dropped={} split_lost={} send_err={} batch_err={} | \
             in: pkts={} rewritten={} dropped={} cache_hidden={} max_len={} max_queued={}us split_lost={} send_err={} batch_err={}",
            self.out_pkts,
            self.out_batches,
            self.out_max_batch,
            self.out_max_len,
            self.out_max_queued_us,
            self.passed,
            self.rewritten,
            self.held,
            self.released,
            self.timed_out,
            self.max_held,
            self.dropped,
            self.out_split_lost,
            self.out_send_errors,
            self.out_batch_errors,
            self.in_pkts,
            self.in_rewritten,
            self.in_dropped,
            self.cache_hidden,
            self.in_max_len,
            self.in_max_queued_us,
            self.in_split_lost,
            self.in_send_errors,
            self.in_batch_errors,
        )
    }
}

fn take(a: &AtomicU64) -> u64 {
    a.swap(0, Ordering::Relaxed)
}

impl Stats {
    fn take(&self) -> StatsSnapshot {
        StatsSnapshot {
            out_pkts: take(&self.out.pkts),
            out_batches: take(&self.out.batches),
            out_max_batch: take(&self.out.max_batch),
            out_max_len: take(&self.out.max_len),
            out_max_queued_us: take(&self.out.max_queued_us),
            out_split_lost: take(&self.out.split_lost),
            out_send_errors: take(&self.out.send_errors),
            out_batch_errors: take(&self.out.batch_errors),
            passed: take(&self.passed),
            rewritten: take(&self.rewritten),
            held: take(&self.held),
            released: take(&self.released),
            timed_out: take(&self.timed_out),
            max_held: take(&self.max_held),
            dropped: take(&self.dropped),
            in_pkts: take(&self.inb.pkts),
            in_rewritten: take(&self.in_rewritten),
            in_dropped: take(&self.in_dropped),
            cache_hidden: take(&self.cache_hidden),
            in_max_len: take(&self.inb.max_len),
            in_max_queued_us: take(&self.inb.max_queued_us),
            in_split_lost: take(&self.inb.split_lost),
            in_send_errors: take(&self.inb.send_errors),
            in_batch_errors: take(&self.inb.batch_errors),
        }
    }
}

fn add(a: &AtomicU64, n: u64) {
    a.fetch_add(n, Ordering::Relaxed);
}

fn max(a: &AtomicU64, v: u64) {
    a.fetch_max(v, Ordering::Relaxed);
}

/// Counts one packet that could not be sent and logs the first ten per
/// stats period, then every power of two.
fn send_failed(st: &DirStats, what: &str, pkt_len: usize, e: &io::Error) {
    let n = st.send_errors.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 10 || n.is_power_of_two() {
        log_error!("{what}: send of a {pkt_len}-byte packet failed: {e} (packet #{n} this period)");
    }
}

/// Counts a failed batch send (its packets are then sent one by one), with
/// the same rate limit as [`send_failed`].
fn batch_failed(st: &DirStats, what: &str, n_pkts: usize, e: &io::Error) {
    let n = st.batch_errors.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 10 || n.is_power_of_two() {
        log_warn!("{what}: batch send of {n_pkts} packets failed: {e}; resending one by one (batch #{n} this period)");
    }
}

/// Counts a packet of a redirected flow dropped because it could not be
/// rewritten, and logs the first ten per stats period, then every power of
/// two. (Router threads defer log lines until their batch is done.)
fn redirect_dropped(counter: &AtomicU64, what: &str, pkt: &[u8]) {
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 10 || n.is_power_of_two() {
        log_warn!(
            "{what}: packet of a redirected flow could not be rewritten; dropped ({} bytes, first {:02x?}) (#{n} this period)",
            pkt.len(),
            &pkt[..pkt.len().min(8)]
        );
    }
}

/// Counts the outcome of one outbound decision.
fn count_outbound(stats: &Stats, action: Action, pkt: &[u8]) {
    match action {
        Action::Pass => add(&stats.passed, 1),
        Action::Send { .. } => add(&stats.rewritten, 1),
        Action::Drop => redirect_dropped(&stats.dropped, "outbound", pkt),
        // Only for inbound packets.
        Action::Cut => {}
    }
}

// ---------------------------------------------------------------------------
// Fail-open

/// Something that can stop the driver from diverting to it.
trait Shut: Send + Sync {
    /// Stop diverting and injecting (non-blocking, takes no router lock,
    /// never closes: the owners close it when they are done with it).
    fn shut(&self);
    /// Stop queueing new packets only (a normal stop: the queue drains).
    fn shut_recv(&self);
}

impl Shut for Handle {
    fn shut(&self) {
        self.shutdown_both();
    }

    fn shut_recv(&self) {
        self.shutdown_recv();
    }
}

type Closer = Box<dyn FnOnce() + Send>;

/// Trips once. On trip: every registered handle is shut down (receive and
/// send) right away, so the driver stops diverting to it, then the closer
/// runs on its own thread to stop the workers. Handles are closed by their
/// last owner, never here.
struct FailOpen {
    /// When the trip's shutdown(BOTH) pass finished, and on how many handles.
    shut_done: OnceLock<(Instant, usize)>,
    tripped: AtomicBool,
    /// Set once, by the one thread that trips; read without a lock, so no
    /// reader (UI, engine) can hold up a trip.
    reason: OnceLock<String>,
    /// Locked by the engine thread ([`register`](Self::register)) at the
    /// watchdog's priority, so a trip never waits behind a preempted holder.
    handles: Mutex<Vec<Weak<dyn Shut>>>,
    closer: Mutex<Option<Closer>>,
}

impl FailOpen {
    fn new() -> FailOpen {
        FailOpen {
            shut_done: OnceLock::new(),
            tripped: AtomicBool::new(false),
            reason: OnceLock::new(),
            handles: Mutex::new(Vec::new()),
            closer: Mutex::new(None),
        }
    }

    fn set_closer(&self, f: Closer) {
        *self.closer.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Tracks a handle. One registered after the trip is shut at once.
    ///
    /// Runs at [`WATCHDOG_PRIORITY`] while it holds the list (review R3): the
    /// caller is the normal-priority engine thread, and if the packet
    /// threads preempted it there, the watchdog's trip would wait for the
    /// list behind them, which is the very stall it is there to end.
    fn register(&self, h: Weak<dyn Shut>) {
        at_ceiling(|| {
            let mut v = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            v.retain(|w| w.strong_count() > 0);
            if self.tripped.load(Ordering::Acquire)
                && let Some(s) = h.upgrade()
            {
                s.shut();
            }
            v.push(h);
        });
    }

    fn reason(&self) -> Option<String> {
        if !self.is_tripped() {
            return None;
        }
        // Tripped but the reason not stored yet (a few instructions): still failed.
        Some(self.reason.get().cloned().unwrap_or_else(|| "fail-open tripped".to_string()))
    }

    fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Acquire)
    }

    /// Shuts every handle down first, then logs: no file I/O (which can
    /// block on the log mutex or the disk) comes before the shutdown. Lines
    /// logged during the shutdown pass (a failed shutdown) are deferred
    /// until it is done.
    fn trip(&self, why: String) {
        if self.tripped.swap(true, Ordering::AcqRel) {
            log_info!("fail-open already tripped; also: {why}");
            return;
        }
        let deferral = crate::logging::defer_scope();
        let _ = self.reason.set(why.clone());
        let handles: Vec<Arc<dyn Shut>> =
            self.handles.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).collect();
        for h in &handles {
            h.shut();
        }
        let n = handles.len();
        drop(handles);
        let _ = self.shut_done.set((Instant::now(), n));
        drop(deferral);
        log_error!("FAIL-OPEN: {why}; every NETWORK handle is shut down so traffic flows normally");
        log_error!("FAIL-OPEN: WinDivertShutdown(BOTH) applied to {n} handle(s)");
        let closer = self.closer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(close) = closer
            && let Err(e) = thread::Builder::new().name("divert-failopen".into()).spawn(close)
        {
            // The handles are already shut down; they close when the router is dropped.
            log_error!("cannot start fail-open closer thread: {e}");
        }
    }
}

/// Lives on a router thread's stack. When the thread ends without a stop
/// request (an error return or a panic), it trips the fail-open.
struct ThreadGuard {
    what: &'static str,
    stopping: Arc<AtomicBool>,
    fail: Arc<FailOpen>,
    exit: RefCell<Option<String>>,
}

impl ThreadGuard {
    fn new(what: &'static str, stopping: &Arc<AtomicBool>, fail: &Arc<FailOpen>) -> ThreadGuard {
        log_info!("{what}: thread started");
        ThreadGuard { what, stopping: stopping.clone(), fail: fail.clone(), exit: RefCell::new(None) }
    }

    fn set_exit(&self, why: String) {
        *self.exit.borrow_mut() = Some(why);
    }
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        let panicking = thread::panicking();
        let why = if panicking {
            "panicked".to_string()
        } else {
            self.exit.borrow_mut().take().unwrap_or_else(|| "returned".to_string())
        };
        if self.stopping.load(Ordering::Acquire) && !panicking {
            log_info!("{}: thread exit ({why}) on request", self.what);
        } else {
            log_error!("{}: thread exit ({why}) WITHOUT a stop request", self.what);
            self.fail.trip(format!("{} thread {why}", self.what));
        }
    }
}

// ---------------------------------------------------------------------------
// Watchdog

/// How long a thread has been busy with one unit of work, if longer than
/// `limit`. `busy_since_us` is 0 when idle, else 1 + start time in µs since
/// the watch epoch; `now_us` is the same clock.
fn stuck_for(busy_since_us: u64, now_us: u64, limit: Duration) -> Option<Duration> {
    if busy_since_us == 0 {
        return None;
    }
    let busy = Duration::from_micros(now_us.saturating_sub(busy_since_us - 1));
    (busy > limit).then_some(busy)
}

/// One router thread's "busy since" marker.
struct Progress {
    name: &'static str,
    epoch: Instant,
    busy_since_us: AtomicU64,
}

impl Progress {
    fn us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.epoch).as_micros() as u64
    }

    /// Starts a unit of work (a received batch, a release). Called by the
    /// thread itself: its log lines are deferred until [`end`](Self::end),
    /// so no file I/O happens inside the window the watchdog measures.
    fn begin(&self) {
        crate::logging::defer_begin();
        self.busy_since_us.store(self.us(Instant::now()) + 1, Ordering::Release);
    }

    /// Back to idle (waiting for packets or for the queue); writes the
    /// deferred log lines.
    fn end(&self) {
        self.busy_since_us.store(0, Ordering::Release);
        crate::logging::defer_end();
    }
}

/// The threads the watchdog looks at, and its stop signal.
struct Watch {
    epoch: Instant,
    list: Mutex<Vec<Weak<Progress>>>,
    stop: Mutex<bool>,
    cv: Condvar,
}

impl Watch {
    fn new(epoch: Instant) -> Watch {
        Watch { epoch, list: Mutex::new(Vec::new()), stop: Mutex::new(false), cv: Condvar::new() }
    }

    /// A marker for a new thread; forgotten when the thread drops it. Holds
    /// the list at [`WATCHDOG_PRIORITY`] (review R3, as in
    /// [`FailOpen::register`]): the watchdog locks it on every check.
    fn track(&self, name: &'static str) -> Arc<Progress> {
        let p = Arc::new(Progress { name, epoch: self.epoch, busy_since_us: AtomicU64::new(0) });
        at_ceiling(|| {
            let mut l = self.list.lock().unwrap_or_else(|e| e.into_inner());
            l.retain(|w| w.strong_count() > 0);
            l.push(Arc::downgrade(&p));
        });
        p
    }

    /// The first thread busy longer than `limit`, and for how long.
    fn check(&self, now: Instant, limit: Duration) -> Option<(&'static str, Duration)> {
        let live: Vec<Arc<Progress>> =
            self.list.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).collect();
        live.iter().find_map(|p| {
            stuck_for(p.busy_since_us.load(Ordering::Acquire), p.us(now), limit).map(|d| (p.name, d))
        })
    }

    /// Watchdog loop: trips `fail` on the first stuck thread, then ends. Ends
    /// too on [`shutdown`](Self::shutdown) or when something else tripped.
    /// Takes no pending/flows/state lock.
    fn run(&self, fail: &FailOpen, limit: Duration) {
        let mut last = Instant::now();
        loop {
            let stopping = *self
                .cv
                .wait_timeout_while(self.stop.lock().unwrap_or_else(|e| e.into_inner()), WATCH_EVERY, |s| !*s)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if stopping || fail.is_tripped() {
                return;
            }
            let now = Instant::now();
            let gap = now.saturating_duration_since(last);
            last = now;
            if !woke_on_time(gap, limit) {
                // The machine was suspended or this thread was starved: a
                // thread "busy" across that gap is not stuck. Look again
                // next round, when it has had the CPU (review #31).
                continue;
            }
            if let Some((name, d)) = self.check(now, limit) {
                // No file I/O before the handles are shut down: `trip`
                // shuts them first and logs after (this line included).
                fail.trip(format!("watchdog: {name} stuck for {} ms", d.as_millis()));
                return;
            }
        }
    }

    fn shutdown(&self) {
        *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cv.notify_all();
    }
}

/// The watchdog's wait ended about when it should have (`gap` since the
/// last wake-up): if it slept much longer, the whole machine (or at least
/// the watchdog) did not run, so "busy for a long time" means nothing.
fn woke_on_time(gap: Duration, limit: Duration) -> bool {
    gap <= WATCH_EVERY + limit / 2
}

/// The `divert-watchdog` thread: raises its priority to [`WATCHDOG_PRIORITY`]
/// with `set` (a failure is logged and the watchdog runs anyway), then
/// [`Watch::run`].
fn watchdog_main(
    watch: &Watch,
    fail: &FailOpen,
    limit: Duration,
    set: &dyn Fn(THREAD_PRIORITY) -> windows::core::Result<()>,
) {
    raise_priority_with("divert-watchdog", WATCHDOG_PRIORITY, set);
    watch.run(fail, limit);
}

// ---------------------------------------------------------------------------
// Interface indexes (spike Variant B): outbound redirects get the chosen
// link's IfIdx with SubIfIdx 0; replies get the default link's original
// IfIdx/SubIfIdx back, learned from the outbound packets they answer.

struct IfMemo {
    v4: AtomicU64,
    v6: AtomicU64,
}

impl IfMemo {
    fn new(default_if: u32) -> IfMemo {
        let v = u64::from(default_if) << 32;
        IfMemo { v4: AtomicU64::new(v), v6: AtomicU64::new(v) }
    }

    fn slot(&self, v6: bool) -> &AtomicU64 {
        if v6 { &self.v6 } else { &self.v4 }
    }

    fn remember(&self, v6: bool, (i, s): (u32, u32)) {
        self.slot(v6).store((u64::from(i) << 32) | u64::from(s), Ordering::Relaxed);
    }

    fn get(&self, v6: bool) -> (u32, u32) {
        let v = self.slot(v6).load(Ordering::Relaxed);
        ((v >> 32) as u32, v as u32)
    }
}

/// Applies an action to a packet's address and bytes. Returns false for Drop.
fn finish(pkt: &mut [u8], addr: &mut WINDIVERT_ADDRESS, action: Action, memo: &IfMemo) -> bool {
    match action {
        Action::Drop | Action::Cut => false,
        Action::Pass => true,
        Action::Send { if_index } => {
            let v6 = addr.ipv6();
            if addr.outbound() {
                if let Some(i) = if_index {
                    memo.remember(v6, net_if(addr));
                    set_net_if(addr, i, 0);
                }
            } else {
                let (i, s) = memo.get(v6);
                set_net_if(addr, i, s);
            }
            calc_checksums(pkt, addr);
            true
        }
    }
}

/// Where [`OutBatch`] sends packets: the handle (a fake in tests).
trait Inject {
    /// `buf` holds `addrs.len()` packets back to back.
    fn send_batch(&self, buf: &[u8], addrs: &[WINDIVERT_ADDRESS]) -> io::Result<()>;
    fn send_one(&self, pkt: &[u8], addr: &WINDIVERT_ADDRESS) -> io::Result<()>;
}

impl Inject for Handle {
    fn send_batch(&self, buf: &[u8], addrs: &[WINDIVERT_ADDRESS]) -> io::Result<()> {
        Handle::send_batch(self, buf, addrs)
    }

    fn send_one(&self, pkt: &[u8], addr: &WINDIVERT_ADDRESS) -> io::Result<()> {
        Handle::send_one(self, pkt, addr)
    }
}

/// Reusable batch of packets to reinject.
struct OutBatch {
    bytes: Vec<u8>,
    addrs: Vec<WINDIVERT_ADDRESS>,
    /// Length of each packet in `bytes`.
    lens: Vec<usize>,
    /// Every packet's IP length field matches its size, so the driver can
    /// split the batch. False after a large-send (length 0) or padded packet.
    delimited: bool,
}

impl OutBatch {
    fn new(batch: usize) -> OutBatch {
        OutBatch {
            bytes: Vec::with_capacity(batch * MTU_MAX),
            addrs: Vec::with_capacity(batch),
            lens: Vec::with_capacity(batch),
            delimited: true,
        }
    }

    fn push(&mut self, pkt: &mut [u8], addr: &WINDIVERT_ADDRESS, action: Action, memo: &IfMemo) {
        let mut a = *addr;
        if finish(pkt, &mut a, action, memo) {
            self.delimited &= ip_packet_len(pkt) == Some(pkt.len());
            self.bytes.extend_from_slice(pkt);
            self.addrs.push(a);
            self.lens.push(pkt.len());
        }
    }

    /// Sends everything queued. One batch call when the driver can split
    /// the batch; if it cannot be split, every packet is sent on its own.
    ///
    /// A failed batch call (WinDivert 2.2 `windivert_write`):
    /// - a packet the stack refused to take (the usual case) is a "soft"
    ///   error: the driver still injects every other packet of the batch and
    ///   only reports the error at the end. Resending would duplicate them
    ///   all, so the batch counts as sent with one packet lost;
    /// - an error that stopped the driver part-way ([`batch_cut_short`]: out
    ///   of memory or resources) leaves the rest unsent, so every packet is
    ///   resent on its own and only those that fail again are lost. Packets
    ///   before the cut go out twice (the driver does not say where it
    ///   stopped); TCP drops the copies, a game sees one duplicate datagram,
    ///   which UDP allows. This needs a kernel allocation failure.
    ///
    /// Either way one bad packet never takes the others (unruled game
    /// packets among them) down with it. Each lost packet is counted.
    fn flush(&mut self, h: &impl Inject, what: &str, st: &DirStats) {
        let n = self.addrs.len();
        let batched = n > 1
            && self.delimited
            && match h.send_batch(&self.bytes, &self.addrs) {
                Ok(()) => true,
                Err(e) => {
                    batch_failed(st, what, n, &e);
                    if batch_cut_short(&e) {
                        false
                    } else {
                        // One packet (unknown which) was refused.
                        add(&st.send_errors, 1);
                        true
                    }
                }
            };
        if !batched {
            let mut off = 0;
            for (a, &len) in self.addrs.iter().zip(&self.lens) {
                if let Err(e) = h.send_one(&self.bytes[off..off + len], a) {
                    send_failed(st, what, len, &e);
                }
                off += len;
            }
        }
        self.bytes.clear();
        self.addrs.clear();
        self.lens.clear();
        self.delimited = true;
    }
}

/// True if a failed batch send stopped the driver part-way, so packets after
/// the failing one were not injected. These are the driver's "hard" errors
/// that can happen to a well-formed batch: out of memory or resources
/// (`STATUS_INSUFFICIENT_RESOURCES` → 1450, `STATUS_NO_MEMORY` → 8, 14), a
/// short buffer (122), or the handle no longer able to send (22, 232; the
/// resend then fails as well, which costs nothing). Any other error is the
/// stack refusing one packet, after which the driver went on with the rest.
fn batch_cut_short(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(8 | 14 | 22 | 122 | 232 | 1450))
}

// ---------------------------------------------------------------------------
// Filters

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Filters {
    outbound: Option<String>,
    inbound: Option<String>,
    default_if: u32,
}

fn addr_clause(field4: &str, field6: &str, a: IpAddr) -> String {
    match a {
        IpAddr::V4(a) => format!("{field4} == {a}"),
        IpAddr::V6(a) => format!("{field6} == {a}"),
    }
}

/// The source addresses whose outbound packets the filter built for `links`
/// captures: every address of the usable default link, if some other usable
/// link has an address (else no outbound handle is opened). A packet from any
/// other source leaves without the router seeing it.
pub fn outbound_sources(links: &[Link]) -> Vec<IpAddr> {
    let Some(default) = links.iter().find(|l| l.is_default && l.usable()) else { return Vec::new() };
    if !links.iter().any(|l| !l.is_default && l.usable() && l.addrs().next().is_some()) {
        return Vec::new();
    }
    default.addrs().collect()
}

/// The addresses whose inbound packets the filter built for `links`
/// captures: those of every usable non-default link. Only a flow rewritten
/// to one of them gets its replies.
pub fn inbound_destinations(links: &[Link]) -> Vec<IpAddr> {
    if !links.iter().any(|l| l.is_default && l.usable()) {
        return Vec::new();
    }
    links.iter().filter(|l| !l.is_default && l.usable()).flat_map(Link::addrs).collect()
}

/// The default link's own IPv4 subnet (first and last address), if the
/// outbound filter built for `links` leaves it alone: while no other usable
/// link's subnet overlaps it. Then no other link reaches a host there
/// directly, so nothing to it can be redirected. With an overlap (Ethernet
/// and Wi-Fi on one LAN) a rule may send LAN traffic out the other link, so
/// it has to be captured.
pub fn bypassed_lan(links: &[Link]) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let (lo, hi) = links.iter().find(|l| l.is_default && l.usable())?.v4_subnet()?;
    let overlap = links
        .iter()
        .filter(|l| !l.is_default && l.usable())
        .filter_map(Link::v4_subnet)
        .any(|(l, h)| l <= hi && lo <= h);
    (!overlap).then_some((lo, hi))
}

/// Destinations the outbound filter built for `links` leaves alone (review
/// M14), so their packets never pass through user space and are never held:
/// the default link's own subnet if [`bypassed_lan`] (LAN copies at gigabit
/// speed), IPv4 multicast, broadcast and reserved space (224.0.0.0 and up),
/// and IPv6 multicast. The engine must never redirect a flow to one of
/// them: its packets would leave unrewritten.
pub fn bypasses_router(remote: IpAddr, links: &[Link]) -> bool {
    match remote {
        IpAddr::V4(a) => {
            a >= Ipv4Addr::new(224, 0, 0, 0) || bypassed_lan(links).is_some_and(|(lo, hi)| (lo..=hi).contains(&a))
        }
        IpAddr::V6(a) => a.is_multicast(),
    }
}

/// The filter terms for [`bypasses_router`], one ` and (...)` per range.
/// (WinDivert's parser takes `!` only before a single test, not before a
/// parenthesised expression, hence the De Morgan form.)
fn bypass_clauses(links: &[Link]) -> String {
    let mut s = String::from(" and (!ip or ip.DstAddr < 224.0.0.0) and (!ipv6 or ipv6.DstAddr < ff00::)");
    if let Some((lo, hi)) = bypassed_lan(links) {
        s.push_str(&format!(" and (!ip or ip.DstAddr < {lo} or ip.DstAddr > {hi})"));
    }
    s
}

/// Source ports for UDP flows that come back to an address they left: the
/// peer can still have a dead session for the old port. Below Windows' own
/// range for programs (49152 and up).
pub const FRESH_PORTS: std::ops::RangeInclusive<u16> = 47000..=48999;

/// Most ports named in a filter; with more, all UDP is captured.
const HELD_MAX: usize = 32;

#[cfg(test)]
fn build_filters(links: &[Link]) -> Filters {
    build_filters_for(links, &Ports::default())
}

/// Outbound: packets from the default link's addresses, except to
/// destinations that [`bypasses_router`]. Inbound: packets to
/// every non-default usable link's addresses, and UDP to [`FRESH_PORTS`] of the
/// default one's. Every address of a link
/// counts ([`Link::addrs`]): IPv6 temporary addresses carry most IPv6
/// traffic. With no non-default usable link nothing can be redirected, so
/// neither handle is opened, but for `held`: the ports of sockets whose flows
/// were given another source port, which the peer would else lose. Inbound
/// also what still comes to the ports in `left` of the default link.
fn build_filters_for(links: &[Link], ports: &Ports) -> Filters {
    let held = &ports.held;
    let Some(default) = links.iter().find(|l| l.is_default && l.usable()) else {
        return Filters::default();
    };
    let others = inbound_destinations(links);
    if others.is_empty() {
        let none = Filters { default_if: default.if_index, ..Filters::default() };
        if held.is_empty() || default.addrs().next().is_none() {
            return none;
        }
        let clause = |f4, f6| default.addrs().map(|a| addr_clause(f4, f6, a)).collect::<Vec<_>>().join(" or ");
        // A filter can only be so long.
        let ports = if held.len() <= HELD_MAX {
            let each: Vec<String> = held.iter().map(|p| format!("udp.SrcPort == {p}")).collect();
            format!(" and ({})", each.join(" or "))
        } else {
            String::new()
        };
        return Filters {
            outbound: Some(format!(
                "outbound and !loopback and udp and ({}){ports}{}",
                clause("ip.SrcAddr", "ipv6.SrcAddr"),
                bypass_clauses(links)
            )),
            inbound: Some(format!(
                "inbound and udp and udp.DstPort >= {} and udp.DstPort <= {} and ({})",
                FRESH_PORTS.start(),
                FRESH_PORTS.end(),
                clause("ip.DstAddr", "ipv6.DstAddr")
            )),
            ..none
        };
    }
    let src: Vec<String> =
        outbound_sources(links).into_iter().map(|a| addr_clause("ip.SrcAddr", "ipv6.SrcAddr", a)).collect();
    let (from, to) = (FRESH_PORTS.start(), FRESH_PORTS.end());
    let fresh = match default.addrs().map(|a| addr_clause("ip.DstAddr", "ipv6.DstAddr", a)).collect::<Vec<_>>() {
        own if own.is_empty() => String::new(),
        own => {
            let left: String = ports.left.iter().take(HELD_MAX).map(|p| format!(" or udp.DstPort == {p}")).collect();
            format!(" or (udp and ((udp.DstPort >= {from} and udp.DstPort <= {to}){left}) and ({}))", own.join(" or "))
        }
    };
    let dst: Vec<String> = others.iter().map(|a| addr_clause("ip.DstAddr", "ipv6.DstAddr", *a)).collect();
    Filters {
        outbound: (!src.is_empty()).then(|| {
            format!("outbound and !loopback and (tcp or udp) and ({}){}", src.join(" or "), bypass_clauses(links))
        }),
        inbound: Some(format!("inbound and (((tcp or udp) and ({})){fresh} or ({}))", dst.join(" or "), dns::FILTER)),
        default_if: default.if_index,
    }
}

/// Whether the outbound filter built for `links` captures `packet`, by the
/// WinDivert DLL's own filter evaluation (no driver, no handle).
#[cfg(test)]
pub(crate) fn outbound_filter_matches(links: &[Link], ports: &Ports, packet: &[u8]) -> bool {
    filter_matches(build_filters_for(links, ports).outbound, true, packet)
}

/// The same for the inbound filter.
#[cfg(test)]
pub(crate) fn inbound_filter_matches(links: &[Link], ports: &Ports, packet: &[u8]) -> bool {
    filter_matches(build_filters_for(links, ports).inbound, false, packet)
}

#[cfg(test)]
fn filter_matches(filter: Option<String>, outbound: bool, packet: &[u8]) -> bool {
    let Some(f) = filter else { return false };
    let f = CString::new(f).unwrap();
    let mut addr = WINDIVERT_ADDRESS::default();
    addr.set_layer(WinDivertLayer::Network);
    addr.set_outbound(outbound);
    // SAFETY: valid NUL-terminated filter, packet buffer and address.
    unsafe {
        windivert_sys::WinDivertHelperEvalFilter(f.as_ptr(), packet.as_ptr().cast(), packet.len() as u32, &addr)
    }
    .as_bool()
}

// ---------------------------------------------------------------------------
// Workers

/// Router tuning. The app uses the default; diagnostics may change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouterOptions {
    /// Packets per WinDivert receive/send call (1 = no batching).
    pub batch: usize,
    /// WinDivert priority of the NETWORK handles.
    pub priority: i16,
}

impl Default for RouterOptions {
    fn default() -> Self {
        RouterOptions { batch: BATCH, priority: 0 }
    }
}

/// What every worker needs.
#[derive(Clone)]
struct Ctx {
    shared: Arc<Shared>,
    memo: Arc<IfMemo>,
    fail: Arc<FailOpen>,
    stats: Arc<Stats>,
    watch: Arc<Watch>,
    opts: RouterOptions,
}

/// The outbound worker's pending queue. `A` is the packet address type
/// (`WINDIVERT_ADDRESS` in the router, anything `Copy` in tests).
struct PendingBox<A = WINDIVERT_ADDRESS> {
    q: Mutex<Pending<A>>,
    len: AtomicUsize,
    cv: Condvar,
    stop: AtomicBool,
    /// The hold thread could not be started: nobody but the receive thread
    /// releases what is queued (review m7).
    no_hold: AtomicBool,
}

impl<A> PendingBox<A> {
    fn new() -> PendingBox<A> {
        PendingBox {
            q: Mutex::new(Pending::new()),
            len: AtomicUsize::new(0),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            no_hold: AtomicBool::new(false),
        }
    }

    /// The receive thread's last step: without a hold thread, flushes what
    /// is still queued instead of losing it.
    fn finish_receiving(&self, release: &mut dyn FnMut(bool)) {
        if self.no_hold.load(Ordering::Acquire) && self.len.load(Ordering::Acquire) > 0 {
            release(true);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending<A>> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hold thread's idle wait: true once the queue has packets, false
    /// when it is empty and a stop was requested or `give_up()` (the router
    /// failed open). The wait is timed, so either is noticed even if no
    /// wake-up comes (diag m1: a drop that could not reach the worker never
    /// sets the stop flag).
    fn wait_for_work(&self, give_up: &dyn Fn() -> bool) -> bool {
        let mut q = self.lock();
        while q.is_empty() {
            if self.stop.load(Ordering::Acquire) || give_up() {
                return false;
            }
            q = self.cv.wait_timeout(q, HOLD_POLL).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(q);
        true
    }
}

/// What the outbound worker does with one captured packet.
#[derive(Debug, PartialEq)]
enum Step<A> {
    /// Reinject the packet (its bytes may have been rewritten in place).
    Emit(Action),
    /// Reinject these bytes instead (a queue-full decision on a copy).
    EmitOwned(Vec<u8>, A, Action),
    /// The packet is in the pending queue; `notify` wakes the hold thread.
    Held { notify: bool },
}

/// The outbound per-packet decision: queue behind a held packet of the same
/// flow, else classify, else hold an unknown first packet.
/// Lock order: pending → flows → links; no guard outlives its statement.
fn decide_outbound<A: Copy>(
    shared: &Shared,
    p: &PendingBox<A>,
    stats: &Stats,
    pkt: &mut [u8],
    addr: &A,
    now: Instant,
) -> Step<A> {
    let if_for = |id: &LinkId| shared.if_index_of(id);
    // A flow with a packet waiting or being sent queues behind it,
    // whatever the queue size (checked and queued under one lock).
    if p.len.load(Ordering::Acquire) > 0
        && let Some(k) = outbound_tuple(pkt)
    {
        let mut q = p.lock();
        if q.contains(&k) {
            // `admit` always holds a packet whose flow it contains.
            let admitted = q.admit(&mut shared.flows(), pkt.to_vec(), *addr, now, &if_for);
            let n = q.len();
            p.len.store(n, Ordering::Release);
            drop(q);
            add(&stats.held, 1);
            max(&stats.max_held, n as u64);
            // A full queue is released at once (QUEUE_MAX).
            return Step::Held { notify: matches!(admitted, Admit::HeldFull) };
        }
        drop(q);
    }
    // Bound first: the flows guard must drop at the `;`. As a match
    // scrutinee it would live through the arms, and the hold arm locks
    // pending and then flows again (a self-deadlock and an order inversion).
    let class = classify_outbound(&mut shared.flows(), pkt, now, &if_for);
    match class {
        Outbound::Known(a) => {
            count_outbound(stats, a, pkt);
            Step::Emit(a)
        }
        Outbound::Unknown { hold: false } => {
            add(&stats.passed, 1);
            Step::Emit(Action::Pass)
        }
        Outbound::Unknown { hold: true } => {
            let mut q = p.lock();
            let admitted = q.admit(&mut shared.flows(), pkt.to_vec(), *addr, now, &if_for);
            let n = q.len();
            p.len.store(n, Ordering::Release);
            drop(q);
            match admitted {
                Admit::Held | Admit::HeldFull => {
                    add(&stats.held, 1);
                    max(&stats.max_held, n as u64);
                    Step::Held { notify: true }
                }
                // Queue full: decided now (route, or Default for life).
                Admit::Emit(data, a, action) => {
                    count_outbound(stats, action, &data);
                    Step::EmitOwned(data, a, action)
                }
            }
        }
    }
}

impl PendingBox {

    /// Releases ready packets (all of them with `flush`) and sends them with
    /// no lock held. Their flows stay "in flight" in the queue until sent, so
    /// later packets of those flows are held instead of overtaking them.
    fn release(&self, ctx: &Ctx, h: &impl Inject, flush: bool) {
        let shared = &ctx.shared;
        let if_for = |id: &LinkId| shared.if_index_of(id);
        let mut out = {
            let mut q = self.lock();
            let out = q.release(&mut shared.flows(), Instant::now(), flush, &if_for);
            add(&ctx.stats.timed_out, q.take_timed_out());
            self.len.store(q.len(), Ordering::Release);
            out
        };
        if out.is_empty() {
            return;
        }
        add(&ctx.stats.released, out.len() as u64);
        // Their flows leave "in flight" even if a send panics: otherwise
        // later packets of those flows would wait behind them for ever.
        let _sent = Sent { p: self, keys: out.iter().map(|(held, _)| *held.key()).collect() };
        for (held, action) in &mut out {
            if matches!(action, Action::Drop | Action::Cut) {
                redirect_dropped(&ctx.stats.dropped, "held", &held.data);
            }
            if finish(&mut held.data, &mut held.addr, *action, &ctx.memo)
                && let Err(e) = h.send_one(&held.data, &held.addr)
            {
                send_failed(&ctx.stats.out, "held", held.data.len(), &e);
            }
        }
    }
}

/// Marks released packets as sent when dropped (also on unwind). Holds no
/// lock until then.
struct Sent<'a, A> {
    p: &'a PendingBox<A>,
    keys: Vec<FiveTuple>,
}

impl<A> Drop for Sent<'_, A> {
    fn drop(&mut self) {
        let mut q = self.p.lock();
        q.sent(self.keys.iter());
        self.p.len.store(q.len(), Ordering::Release);
    }
}

/// The hold thread's loop: waits for held packets and releases them
/// (`release(flush)`) every [`TICK`] while any are queued. Returns why it
/// ended.
///
/// - A stop (filter swap, router stop) keeps releasing normally until the
///   queue is empty: a held flow still gets its route if the decision comes
///   within [`HOLD_MAX`](logic::HOLD_MAX) (the engine keeps running while old workers stop),
///   instead of being sent Default for life at once (review #16).
/// - After a fail-open (`tripped()`) the handle is shut, so nothing is
///   waited for: what is queued is released at once and the thread ends,
///   even if no stop ever reaches it (diag m1).
fn hold_loop<A>(p: &PendingBox<A>, prog: &Progress, tripped: &dyn Fn() -> bool, release: &mut dyn FnMut(bool)) -> String {
    loop {
        if !p.wait_for_work(tripped) {
            return if tripped() { "fail-open tripped".into() } else { "queue drained after stop".into() };
        }
        let flush = tripped();
        prog.begin();
        release(flush);
        prog.end();
        if !flush {
            // std's sleep uses a high-resolution timer on Windows 10+.
            thread::sleep(TICK);
        }
    }
}

struct Worker {
    name: &'static str,
    handle: Arc<dyn Shut>,
    stopping: Arc<AtomicBool>,
    fail: Arc<FailOpen>,
    recv: Option<JoinHandle<()>>,
    hold: Option<(Arc<PendingBox>, JoinHandle<()>)>,
}

impl Worker {
    /// Stops the worker, waiting for its threads until `deadline` at most:
    /// shuts the handle down for receive, lets the receive thread drain the
    /// queue, then the hold thread release what it holds (each packet within
    /// [`HOLD_MAX`](logic::HOLD_MAX): on its route if decided by then). Takes no lock (the hold thread
    /// polls its stop flag, so the wake-up needs none). A thread still
    /// running at the deadline is left behind (detached) and the router
    /// fails open: every handle is shut down; the stuck thread's handle is
    /// leaked until it ends. Returns whether every thread ended.
    fn stop(mut self, deadline: Instant) -> bool {
        let t0 = Instant::now();
        self.stopping.store(true, Ordering::Release);
        self.handle.shut_recv();
        let mut stuck = Vec::new();
        if let Some(t) = self.recv.take()
            && deadline::join_until(t, deadline).is_none()
        {
            stuck.push("receive");
        }
        if let Some((p, t)) = self.hold.take() {
            p.stop.store(true, Ordering::Release);
            p.cv.notify_all();
            if deadline::join_until(t, deadline).is_none() {
                stuck.push("hold");
            }
        }
        let ms = t0.elapsed().as_millis();
        if stuck.is_empty() {
            log_info!("{} worker stopped in {ms} ms", self.name);
            return true;
        }
        let why = format!("{} worker: {} thread(s) did not stop within {ms} ms", self.name, stuck.join("+"));
        log_error!("{why}; left running, its handle is LEAKED (shut down, still open) until it ends");
        self.fail.trip(why);
        false
        // Our Arc<Handle> drops here; the detached thread holds another.
    }
}

/// Called first on each packet thread: above-normal priority, so a busy
/// high-priority game cannot delay its own packets in our queue (or starve
/// a thread into a false watchdog trip). The threads block in the driver
/// or on a condvar when idle, so this costs nothing at rest.
fn raise_priority(what: &str) {
    raise_priority_with(what, PACKET_PRIORITY, &set_this_thread_priority);
}

/// Packet threads (`divert-out`, `divert-hold`, `divert-in`).
const PACKET_PRIORITY: THREAD_PRIORITY = THREAD_PRIORITY_HIGHEST;
/// The watchdog: above the packet threads, so a packet thread spinning on a
/// saturated CPU cannot delay the fail-open trip it is there to make. It
/// sleeps almost all the time, so this costs nothing.
const WATCHDOG_PRIORITY: THREAD_PRIORITY = THREAD_PRIORITY_TIME_CRITICAL;
const _: () = assert!(WATCHDOG_PRIORITY.0 >= PACKET_PRIORITY.0, "the watchdog must not run below the packet threads");

/// Runs `f` at [`WATCHDOG_PRIORITY`] and restores the thread's priority
/// after (priority ceiling). For the few short sections in which a
/// non-packet thread holds a lock the watchdog takes. If the priority
/// cannot be read or raised, `f` runs anyway.
fn at_ceiling<R>(f: impl FnOnce() -> R) -> R {
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
    // SAFETY: GetCurrentThread is a pseudo-handle for this thread; no close.
    let before = unsafe { GetThreadPriority(GetCurrentThread()) };
    // THREAD_PRIORITY_ERROR_RETURN (MAXLONG) on failure.
    let raised = before != i32::MAX && before < WATCHDOG_PRIORITY.0 && set_this_thread_priority(WATCHDOG_PRIORITY).is_ok();
    struct Restore(Option<i32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(p) = self.0 {
                let _ = set_this_thread_priority(THREAD_PRIORITY(p));
            }
        }
    }
    let _restore = Restore(raised.then_some(before));
    f()
}

/// Sets the calling thread's priority.
fn set_this_thread_priority(p: THREAD_PRIORITY) -> windows::core::Result<()> {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
    // SAFETY: GetCurrentThread is a pseudo-handle for this thread; no close.
    unsafe { SetThreadPriority(GetCurrentThread(), p) }
}

/// Asks `set` for priority `p`. A failure is logged, never fatal: the thread
/// runs on at normal priority. Returns whether it worked.
fn raise_priority_with(
    what: &str,
    p: THREAD_PRIORITY,
    set: &dyn Fn(THREAD_PRIORITY) -> windows::core::Result<()>,
) -> bool {
    match set(p) {
        Ok(()) => true,
        Err(e) => {
            log_warn!("{what}: cannot raise thread priority to {}: {e}", p.0);
            false
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, DivertError> {
    thread::Builder::new().name(name.into()).spawn(f).map_err(DivertError::Spawn)
}

/// Receives until the handle is drained after a shutdown or fails. Returns
/// why it stopped. `batch` is the starting batch size; a batch that cannot
/// be split drops to single-packet receives for good.
fn recv_loop(
    h: &Handle,
    what: &str,
    batch: usize,
    st: &DirStats,
    progress: &Progress,
    mut each: impl FnMut(&mut [u8], &WINDIVERT_ADDRESS, Instant),
    mut after: impl FnMut(),
) -> String {
    let mut cap = batch.max(1);
    let mut buf = vec![0u8; cap * MTU_MAX];
    let mut addrs = vec![WINDIVERT_ADDRESS::default(); cap];
    loop {
        let (n_bytes, n) = match h.recv_batch(&mut buf, &mut addrs[..cap]) {
            Ok(r) => r,
            Err(e) if e.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER) => {
                log_warn!("{what}: recv: packet larger than the buffer, skipped: {e}");
                continue;
            }
            Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA) => return "handle shut down and drained".into(),
            Err(e) => {
                log_error!("{what}: recv failed: {e}");
                return format!("recv error: {e}");
            }
        };
        progress.begin();
        let now = Instant::now();
        if n > 0 {
            add(&st.pkts, n as u64);
            add(&st.batches, 1);
            max(&st.max_batch, n as u64);
            max(&st.max_queued_us, queued_us(addrs[0].timestamp));
        }
        let lens = split_batch(&buf[..n_bytes], n);
        let mut off = 0;
        for (addr, len) in addrs[..n].iter().zip(&lens) {
            max(&st.max_len, *len as u64);
            each(&mut buf[off..off + len], addr, now);
            off += len;
        }
        if lens.len() < n {
            let lost = n - lens.len();
            add(&st.split_lost, lost as u64);
            log_error!(
                "{what}: cannot split a {n}-packet batch of {n_bytes} bytes after {} packet(s); {lost} lost; \
                 next bytes {:02x?}; switching to single-packet receives",
                lens.len(),
                &buf[off..n_bytes.min(off + 8)]
            );
            cap = 1;
        }
        after();
        progress.end();
    }
}

fn start_outbound(filter: &str, ctx: &Ctx) -> Result<Worker, DivertError> {
    let opts = ctx.opts;
    let handle = Arc::new(Handle::open(filter, WinDivertLayer::Network, WinDivertFlags::new(), opts.priority)?);
    ctx.fail.register(Arc::downgrade(&handle) as Weak<dyn Shut>);
    let stopping = Arc::new(AtomicBool::new(false));
    let pending = Arc::new(PendingBox::new());

    let (h, c, p, s) = (handle.clone(), ctx.clone(), pending.clone(), stopping.clone());
    let prog = ctx.watch.track("divert-out");
    let recv = spawn("divert-out", move || {
        let guard = ThreadGuard::new("divert-out", &s, &c.fail);
        raise_priority("divert-out");
        let out = RefCell::new(OutBatch::new(opts.batch.max(1)));
        let sh = &c.shared;
        let stats = &c.stats;
        let why = recv_loop(
            &h,
            "outbound",
            opts.batch,
            &stats.out,
            &prog,
            |pkt, addr, now| {
                #[cfg(feature = "stall-test")]
                stall::maybe_stall(sh);
                match decide_outbound(sh, &p, stats, pkt, addr, now) {
                Step::Emit(a) => out.borrow_mut().push(pkt, addr, a, &c.memo),
                Step::EmitOwned(mut data, a, action) => out.borrow_mut().push(&mut data, &a, action, &c.memo),
                Step::Held { notify } => {
                    if notify {
                        p.cv.notify_one();
                    }
                }
                }
            },
            || {
                out.borrow_mut().flush(&*h, "outbound", &stats.out);
                if p.len.load(Ordering::Acquire) > 0 {
                    p.release(&c, &*h, false);
                }
            },
        );
        p.finish_receiving(&mut |flush| p.release(&c, &*h, flush));
        guard.set_exit(why);
    })?;

    let (h, c, p, s) = (handle.clone(), ctx.clone(), pending.clone(), stopping.clone());
    let prog = ctx.watch.track("divert-hold");
    let hold = spawn("divert-hold", move || {
        let guard = ThreadGuard::new("divert-hold", &s, &c.fail);
        raise_priority("divert-hold");
        let why = hold_loop(&p, &prog, &|| c.fail.is_tripped(), &mut |flush| p.release(&c, &*h, flush));
        guard.set_exit(why);
    });
    let hold = match hold {
        Ok(t) => t,
        Err(e) => {
            // No join here: the caller holds the router state lock (diag m2).
            // The receive thread drains and ends by itself after the
            // receive shutdown; it owns its handle until then.
            pending.no_hold.store(true, Ordering::Release);
            stopping.store(true, Ordering::Release);
            handle.shut_recv();
            drop(recv);
            log_error!("outbound worker: hold thread did not start; receive thread detached and stopping");
            return Err(e);
        }
    };
    let fail = ctx.fail.clone();
    Ok(Worker { name: "outbound", handle, stopping, fail, recv: Some(recv), hold: Some((pending, hold)) })
}

fn start_inbound(filter: &str, ctx: &Ctx) -> Result<Worker, DivertError> {
    let opts = ctx.opts;
    let handle = Arc::new(Handle::open(filter, WinDivertLayer::Network, WinDivertFlags::new(), opts.priority)?);
    ctx.fail.register(Arc::downgrade(&handle) as Weak<dyn Shut>);
    let stopping = Arc::new(AtomicBool::new(false));
    let (h, c, s) = (handle.clone(), ctx.clone(), stopping.clone());
    let prog = ctx.watch.track("divert-in");
    let recv = spawn("divert-in", move || {
        let guard = ThreadGuard::new("divert-in", &s, &c.fail);
        raise_priority("divert-in");
        let out = RefCell::new(OutBatch::new(opts.batch.max(1)));
        let why = recv_loop(
            &h,
            "inbound",
            opts.batch,
            &c.stats.inb,
            &prog,
            |pkt, addr, now| {
                if c.shared.steam_leaves_default.load(Ordering::Relaxed)
                    && let Some(len) = dns::hide_provider_cache(pkt, &c.shared.links())
                {
                    let mut addr = *addr;
                    calc_checksums(&mut pkt[..len], &mut addr);
                    out.borrow_mut().push(&mut pkt[..len], &addr, Action::Pass, &c.memo);
                    add(&c.stats.cache_hidden, 1);
                    return;
                }
                let a = on_inbound(&mut c.shared.flows(), pkt, now);
                match a {
                    Action::Pass => {}
                    Action::Send { .. } => add(&c.stats.in_rewritten, 1),
                    Action::Drop => redirect_dropped(&c.stats.in_dropped, "inbound", pkt),
                    Action::Cut => {}
                }
                out.borrow_mut().push(pkt, addr, a, &c.memo);
            },
            || out.borrow_mut().flush(&*h, "inbound", &c.stats.inb),
        );
        guard.set_exit(why);
    })?;
    let fail = ctx.fail.clone();
    Ok(Worker { name: "inbound", handle, stopping, fail, recv: Some(recv), hold: None })
}

// ---------------------------------------------------------------------------
// Router

#[derive(Default)]
struct State {
    filters: Filters,
    out: Option<Worker>,
    inb: Option<Worker>,
}

struct Inner {
    ctx: Ctx,
    state: Mutex<State>,
}

/// What [`Router::update_filters`] did. One handle can swap while the other
/// fails to open, so each is reported by itself.
#[derive(Debug)]
pub struct FilterUpdate {
    /// The active outbound filter is now the one for the given links.
    pub outbound: bool,
    /// The same for the inbound filter.
    pub inbound: bool,
    pub error: Option<DivertError>,
}

impl FilterUpdate {
    fn failed(error: DivertError) -> FilterUpdate {
        FilterUpdate { outbound: false, inbound: false, error: Some(error) }
    }
}

pub struct Router {
    inner: Arc<Inner>,
    watchdog: Option<JoinHandle<()>>,
}

impl Router {
    /// Opens the NETWORK-layer handles for the links currently in
    /// `shared.links` and starts their threads.
    pub fn start(shared: Arc<Shared>) -> Result<Router, DivertError> {
        Router::start_with(shared, RouterOptions::default())
    }

    /// [`start`](Self::start) with explicit options.
    pub fn start_with(shared: Arc<Shared>, opts: RouterOptions) -> Result<Router, DivertError> {
        let opts = RouterOptions { batch: opts.batch.clamp(1, 64), ..opts };
        log_info!("router start (batch {}, priority {})", opts.batch, opts.priority);
        let links = shared.links().clone();
        let ctx = Ctx {
            shared,
            memo: Arc::new(IfMemo::new(0)),
            fail: Arc::new(FailOpen::new()),
            stats: Arc::new(Stats::default()),
            watch: Arc::new(Watch::new(Instant::now())),
            opts,
        };
        let inner = Arc::new(Inner { ctx, state: Mutex::new(State::default()) });
        let weak = Arc::downgrade(&inner);
        inner.ctx.fail.set_closer(Box::new(move || {
            if let Some(i) = weak.upgrade() {
                i.stop_all("fail-open");
            }
        }));
        let (watch, fail) = (inner.ctx.watch.clone(), inner.ctx.fail.clone());
        let watchdog =
            spawn("divert-watchdog", move || watchdog_main(&watch, &fail, STUCK_AFTER, &set_this_thread_priority))?;
        // Constructed first so that a failed start is cleaned up by Drop.
        let r = Router { inner, watchdog: Some(watchdog) };
        let mut st = r.inner.lock_state_within(STATE_WAIT).ok_or_else(|| state_busy("start"))?;
        let (res, old) = r.inner.apply(&mut st, &links);
        drop(st);
        debug_assert!(old.is_empty());
        res.error.map_or(Ok(r), Err)
    }

    /// Stores `links` in `Shared::links` and rebuilds any filter that changed:
    /// the new handle is opened before the old one is shut down and drained,
    /// so no packet escapes rewriting. On failure the old handle stays (and
    /// the change is retried on the next call); the result says which of the
    /// two filters are current, and has the error for the caller to report. The old workers are stopped after the state
    /// lock is released, with a deadline.
    pub fn update_filters(&self, links: &[Link]) -> FilterUpdate {
        // Holding the state lock across the link store and the swap keeps
        // concurrent calls from interleaving their link lists and filters.
        let Some(mut st) = self.inner.lock_state_within(STATE_WAIT) else {
            let e = state_busy("filter update");
            self.inner.ctx.fail.trip(e.to_string());
            return FilterUpdate::failed(e);
        };
        match deadline::write_within(&self.inner.ctx.shared.links, STATE_WAIT) {
            Some(mut l) => *l = links.to_vec(),
            None => {
                drop(st);
                let why = "filter update: link list lock busy".to_string();
                self.inner.ctx.fail.trip(why.clone());
                return FilterUpdate::failed(DivertError::Tripped(why));
            }
        }
        let (res, old) = self.inner.apply(&mut st, links);
        drop(st);
        stop_workers_detached(old);
        res
    }

    /// Diagnostics: reopens every running handle even though its filter did
    /// not change (the same swap path a link change takes).
    pub fn reopen(&self) {
        let Some(mut st) = self.inner.lock_state_within(STATE_WAIT) else {
            log_error!("reopen: {}", state_busy("reopen"));
            return;
        };
        let links = self.inner.ctx.shared.links().clone();
        // A real filter is never empty, so this forces a rebuild.
        st.filters.outbound = st.out.as_ref().map(|_| String::new());
        st.filters.inbound = st.inb.as_ref().map(|_| String::new());
        log_info!("reopen requested");
        let (res, old) = self.inner.apply(&mut st, &links);
        drop(st);
        if let Some(e) = res.error {
            log_error!("reopen failed: {e}");
        }
        stop_workers_detached(old);
    }

    /// Why the router failed open, if it did. A failed router has shut down
    /// its handles and never reopens them.
    pub fn failure(&self) -> Option<String> {
        self.inner.ctx.fail.reason()
    }

    /// After a trip: when shutdown(BOTH) had been applied, and to how many
    /// handles (diagnostics).
    pub fn fail_open_shutdown(&self) -> Option<(Instant, usize)> {
        self.inner.ctx.fail.shut_done.get().copied()
    }

    /// Counters since the previous call.
    pub fn take_stats(&self) -> StatsSnapshot {
        self.inner.ctx.stats.take()
    }

    /// Logs (and resets) the counters.
    pub fn log_stats(&self) {
        log_info!("stats: {}", self.take_stats());
    }

    /// Stops every worker and the watchdog. Bounded: see the `Drop` impl.
    pub fn stop(self) {
        // Drop does the work.
    }
}

#[cfg(test)]
impl Router {
    /// A router with no workers or watchdog that has already failed open
    /// (for engine tests; opens no WinDivert handle).
    pub(crate) fn tripped_for_test(shared: Arc<Shared>, why: &str) -> Router {
        let ctx = Ctx {
            shared,
            memo: Arc::new(IfMemo::new(0)),
            fail: Arc::new(FailOpen::new()),
            stats: Arc::new(Stats::default()),
            watch: Arc::new(Watch::new(Instant::now())),
            opts: RouterOptions::default(),
        };
        ctx.fail.trip(why.to_string());
        Router { inner: Arc::new(Inner { ctx, state: Mutex::new(State::default()) }), watchdog: None }
    }
}

fn state_busy(what: &str) -> DivertError {
    DivertError::Tripped(format!("{what}: router state lock busy for {} ms", STATE_WAIT.as_millis()))
}

/// Stops `workers` (already out of the router state) by `deadline`.
fn stop_workers(workers: Vec<Worker>, deadline: Instant) {
    for w in workers {
        w.stop(deadline);
    }
}

/// Stops replaced workers on their own thread, so the caller (the engine)
/// keeps deciding new flows meanwhile: packets the old hold queue still
/// holds then get their route instead of timing out to Default (review
/// #16). The stop is bounded and fails open on a stuck thread as before.
/// If no thread can be started, stops them here.
fn stop_workers_detached(workers: Vec<Worker>) {
    if workers.is_empty() {
        return;
    }
    let slot = Arc::new(Mutex::new(Some(workers)));
    let s2 = slot.clone();
    let r = thread::Builder::new().name("divert-stop".into()).spawn(move || {
        let w = s2.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = w {
            stop_workers(w, Instant::now() + STOP_WAIT);
        }
    });
    if let Err(e) = r {
        log_warn!("cannot start a thread to stop replaced workers ({e}); stopping them here");
        let w = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = w {
            stop_workers(w, Instant::now() + STOP_WAIT);
        }
    }
}

impl Inner {
    fn lock_state_within(&self, wait: Duration) -> Option<MutexGuard<'_, State>> {
        deadline::lock_within(&self.state, wait)
    }

    /// Opens the workers `links` need and swaps them into `st`. Returns the
    /// replaced workers: the caller stops them after releasing the state
    /// lock (never join under it).
    fn apply(&self, st: &mut State, links: &[Link]) -> (FilterUpdate, Vec<Worker>) {
        let mut old = Vec::new();
        if let Some(why) = self.ctx.fail.reason() {
            return (FilterUpdate::failed(DivertError::Tripped(why)), old);
        }
        let ports = self.ctx.shared.ports.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let want = build_filters_for(links, &ports);
        if want.default_if != st.filters.default_if {
            log_info!("default interface {} -> {}", st.filters.default_if, want.default_if);
            self.ctx.memo.remember(false, (want.default_if, 0));
            self.ctx.memo.remember(true, (want.default_if, 0));
            st.filters.default_if = want.default_if;
        }
        let mut first_err = None;

        if want.outbound != st.filters.outbound {
            log_info!("outbound filter {:?} -> {:?}", st.filters.outbound, want.outbound);
            let new = match &want.outbound {
                Some(f) => start_outbound(f, &self.ctx).map(Some),
                None => Ok(None),
            };
            match new {
                Ok(new) => {
                    old.extend(std::mem::replace(&mut st.out, new));
                    st.filters.outbound = want.outbound.clone();
                }
                Err(e) => first_err = Some(e),
            }
        }
        if want.inbound != st.filters.inbound {
            log_info!("inbound filter {:?} -> {:?}", st.filters.inbound, want.inbound);
            let new = match &want.inbound {
                Some(f) => start_inbound(f, &self.ctx).map(Some),
                None => Ok(None),
            };
            match new {
                Ok(new) => {
                    old.extend(std::mem::replace(&mut st.inb, new));
                    st.filters.inbound = want.inbound.clone();
                }
                Err(e) => first_err = first_err.or(Some(e)),
            }
        }
        let done = FilterUpdate {
            outbound: st.filters.outbound == want.outbound,
            inbound: st.filters.inbound == want.inbound,
            error: first_err,
        };
        (done, old)
    }

    /// Takes the workers out of the state, trying the lock for at most
    /// `wait`. `None` if it stayed busy.
    fn take_workers_within(&self, wait: Duration) -> Option<Vec<Worker>> {
        let mut st = self.lock_state_within(wait)?;
        st.filters = Filters::default();
        let w: Vec<Worker> = st.out.take().into_iter().chain(st.inb.take()).collect();
        drop(st);
        Some(w)
    }

    /// Stops every worker. Never blocks for long and takes no pending/flows
    /// lock: the state lock is only tried, each worker gets a deadline, and
    /// a stuck thread is left behind (see [`Worker::stop`]). Used by the
    /// fail-open closer and by drop; whichever runs second finds nothing
    /// left. Handles close when their last owner drops them.
    fn stop_all(&self, why: &str) {
        let wait = if self.ctx.fail.is_tripped() { FAIL_GRACE } else { STOP_WAIT };
        let Some(workers) = self.take_workers_within(wait) else {
            // Something holds the state lock (it never joins under it, so
            // it is itself stuck). Fail open: shut every handle down.
            log_error!("router stop ({why}): state lock busy; workers left running");
            self.ctx.fail.trip(format!("router stop ({why}): state lock busy"));
            return;
        };
        if workers.is_empty() {
            log_info!("router stop ({why}): no workers left to stop");
            return;
        }
        log_info!("router stopping {} worker(s) ({why})", workers.len());
        let deadline = Instant::now() + wait;
        let all = workers.into_iter().fold(true, |ok, w| w.stop(deadline) & ok);
        if all {
            log_info!("router stopped ({why})");
        } else {
            log_error!("router stop ({why}): some threads left running; their handles are shut down");
        }
    }
}

impl Drop for Router {
    /// Bounded in every case. A tripped router is stopped on a detached
    /// thread (the engine must not wait on it at all); otherwise the workers
    /// are stopped here with deadlines while the watchdog still runs (a stop
    /// that hangs past it fails open), then the watchdog ends.
    fn drop(&mut self) {
        if self.inner.ctx.fail.is_tripped() {
            let inner = self.inner.clone();
            let watchdog = self.watchdog.take();
            let r = thread::Builder::new().name("divert-drop".into()).spawn(move || {
                inner.stop_all("router dropped after fail-open");
                inner.ctx.watch.shutdown();
                if let Some(t) = watchdog {
                    let _ = deadline::join_within(t, WATCHDOG_JOIN);
                }
            });
            if let Err(e) = r {
                // The handles are shut down; the threads end on their own.
                log_error!("cannot start router drop thread: {e}; leaving the tripped router behind");
            }
            return;
        }
        self.inner.stop_all("router dropped");
        self.inner.ctx.watch.shutdown();
        if let Some(t) = self.watchdog.take()
            && deadline::join_within(t, WATCHDOG_JOIN).is_none()
        {
            log_error!("watchdog thread did not end; left running");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkKind;
    use crate::testutil::*;

    #[test]
    fn the_user_is_told_the_error_without_the_filter() {
        let source = || io::Error::from_raw_os_error(5);
        let e = DivertError::Open { filter: "ip.SrcAddr == 192.168.1.20".into(), source: source() };
        assert!(e.to_string().contains("(filter: ip.SrcAddr == 192.168.1.20)"), "for the log: {e}");
        let text = e.for_user();
        assert_eq!(text, format!("cannot open WinDivert handle: {} (access denied: run as administrator)", source()));
        let e = DivertError::Tripped("why".into());
        assert_eq!(e.for_user(), e.to_string());
    }

    fn inbound(addrs: &str, own: &str) -> String {
        let fresh = format!("udp and ((udp.DstPort >= 47000 and udp.DstPort <= 48999)) and ({own})");
        format!("inbound and (((tcp or udp) and ({addrs})) or ({fresh}) or ({}))", dns::FILTER)
    }

    fn link(id: &str, if_index: u32, v4: Option<&str>, v6: Option<&str>, is_default: bool) -> Link {
        Link {
            id: LinkId(id.into()),
            name: id.into(),
            kind: LinkKind::Ethernet,
            if_index,
            v4: v4.map(|s| s.parse().unwrap()),
            v4_prefix: 0,
            v6: v6.map(|s| s.parse().unwrap()),
            v6_other: Vec::new(),
            has_gateway: true,
            up: true,
            is_default,
        }
    }

    #[test]
    fn filters_capture_default_out_and_other_links_in() {
        let links = vec![
            link("eth", 7, Some("192.168.1.20"), Some("2001:db8::20"), true),
            link("tether", 16, Some("172.20.10.2"), None, false),
            link("wifi", 9, Some("10.0.0.5"), Some("2001:db8:1::5"), false),
        ];
        let f = build_filters(&links);
        assert_eq!(
            f.outbound.as_deref(),
            Some(
                "outbound and !loopback and (tcp or udp) and (ip.SrcAddr == 192.168.1.20 or ipv6.SrcAddr == 2001:db8::20) \
                 and (!ip or ip.DstAddr < 224.0.0.0) and (!ipv6 or ipv6.DstAddr < ff00::)"
            )
        );
        assert_eq!(
            f.inbound.as_deref(),
            Some(&*inbound("ip.DstAddr == 172.20.10.2 or ip.DstAddr == 10.0.0.5 or ipv6.DstAddr == 2001:db8:1::5",
                "ip.DstAddr == 192.168.1.20 or ipv6.DstAddr == 2001:db8::20"))
        );
        assert_eq!(f.default_if, 7);
    }

    #[test]
    fn of_the_default_links_own_packets_only_answers_to_our_ports_come_in() {
        let links =
            [link("eth", 7, Some("192.168.1.20"), None, true), link("tether", 16, Some("172.20.10.2"), None, false)];
        let udp = |port| crate::testutil::build_v4_udp("155.133.1.1", "192.168.1.20", 27020, port, b"x");
        let left = Ports { left: vec![27015], ..Ports::default() };
        for (port, caught) in [(27015, true), (27016, false), (47000, true)] {
            assert_eq!(inbound_filter_matches(&links, &left, &udp(port)), caught, "{port}");
        }
        for (port, caught) in [(46999, false), (47000, true), (48999, true), (49000, false), (27015, false)] {
            assert_eq!(inbound_filter_matches(&links, &Ports::default(), &udp(port)), caught, "{port}");
        }
        assert!(!inbound_filter_matches(&links, &Ports::default(), &crate::testutil::build_v4_tcp("1.1.1.1", "192.168.1.20", 443, 47001, b"")));
    }

    #[test]
    fn filters_match_every_ipv6_address_of_each_link() {
        let mut eth = link("eth", 7, Some("192.168.1.20"), Some("2001:db8::bbbb"), true);
        eth.v6_other = vec!["2001:db8::1".parse().unwrap(), "2001:db8::aaaa".parse().unwrap()];
        let mut tether = link("tether", 16, Some("172.20.10.2"), Some("2a00:1::cccc"), false);
        tether.v6_other = vec!["2a00:1::2".parse().unwrap()];
        let f = build_filters(&[eth, tether]);
        assert_eq!(
            f.outbound.as_deref(),
            Some(
                "outbound and !loopback and (tcp or udp) and (ip.SrcAddr == 192.168.1.20 or \
                 ipv6.SrcAddr == 2001:db8::bbbb or ipv6.SrcAddr == 2001:db8::1 or ipv6.SrcAddr == 2001:db8::aaaa) \
                 and (!ip or ip.DstAddr < 224.0.0.0) and (!ipv6 or ipv6.DstAddr < ff00::)"
            )
        );
        assert_eq!(
            f.inbound.as_deref(),
            Some(
                &*inbound("ip.DstAddr == 172.20.10.2 or ipv6.DstAddr == 2a00:1::cccc or \
                 ipv6.DstAddr == 2a00:1::2", "ip.DstAddr == 192.168.1.20 or ipv6.DstAddr == 2001:db8::bbbb or \
                 ipv6.DstAddr == 2001:db8::1 or ipv6.DstAddr == 2001:db8::aaaa")
            )
        );
    }

    #[test]
    fn lan_multicast_and_broadcast_bypass_the_router() {
        // Review M14: the default link's own subnet never goes through user space.
        let mut eth = link("eth", 7, Some("192.168.1.20"), Some("2001:db8::20"), true);
        eth.v4_prefix = 24;
        let tether = link("tether", 16, Some("172.20.10.2"), None, false);
        let links = [eth.clone(), tether];
        let f = build_filters(&links).outbound.unwrap();
        assert!(f.ends_with(" and (!ip or ip.DstAddr < 192.168.1.0 or ip.DstAddr > 192.168.1.255)"), "{f}");
        for (dst, bypass) in [
            ("192.168.1.1", true),
            ("192.168.1.255", true),
            ("192.168.2.1", false),
            ("1.1.1.1", false),
            ("224.0.0.251", true),
            ("239.255.255.250", true),
            ("255.255.255.255", true),
            ("ff02::fb", true),
            ("2606:4700::1111", false),
        ] {
            assert_eq!(bypasses_router(dst.parse().unwrap(), &links), bypass, "{dst}");
        }
        // Unknown prefix: only multicast/broadcast bypass.
        eth.v4_prefix = 0;
        assert!(!bypasses_router("192.168.1.1".parse().unwrap(), &[eth.clone()]));
        assert!(!build_filters(&[eth, link("t", 16, Some("172.20.10.2"), None, false)]).outbound.unwrap().contains("192.168.1.0"));
    }

    #[test]
    fn the_lan_is_captured_while_another_link_is_on_it() {
        let net = |id: &str, ix, v4: &str, prefix, default| {
            let mut l = link(id, ix, Some(v4), None, default);
            l.v4_prefix = prefix;
            l
        };
        let eth = net("eth", 7, "192.168.10.20", 24, true);
        let wifi = net("wifi", 9, "192.168.10.30", 24, false);
        let tether = net("tether", 16, "172.20.10.2", 28, false);
        let nas: IpAddr = "192.168.10.5".parse().unwrap();
        let shared = [eth.clone(), wifi.clone(), tether.clone()];
        assert_eq!(bypassed_lan(&shared), None);
        assert!(!build_filters(&shared).outbound.unwrap().contains("192.168.10.0"));
        assert!(!bypasses_router(nas, &shared));
        assert!(bypasses_router("224.0.0.251".parse().unwrap(), &shared), "multicast stays out");
        // Wi-Fi goes down, or off the LAN: the filter changes.
        let mut down = wifi.clone();
        down.up = false;
        for other in [down, net("wifi", 9, "10.0.0.5", 24, false)] {
            let links = [eth.clone(), other, tether.clone()];
            assert!(bypasses_router(nas, &links));
            assert_ne!(build_filters(&links).outbound, build_filters(&shared).outbound);
        }
        // Different prefix lengths still overlap, either way round.
        assert_eq!(bypassed_lan(&[eth, net("wifi", 9, "192.168.200.1", 16, false)]), None);
        assert_eq!(bypassed_lan(&[net("eth", 7, "192.168.1.1", 16, true), wifi]), None);
    }

    /// Compiles a filter with the WinDivert DLL's own compiler (no driver,
    /// no handle).
    fn compile(filter: &str, layer: WinDivertLayer) -> Result<(), String> {
        let c = CString::new(filter).unwrap();
        let mut obj = vec![0u8; 64 * 1024];
        let mut err: *const std::os::raw::c_char = std::ptr::null();
        let mut pos = 0u32;
        // SAFETY: valid NUL-terminated filter, writable buffer of the given
        // length, valid out pointers.
        let ok = unsafe {
            windivert_sys::WinDivertHelperCompileFilter(
                c.as_ptr(),
                layer,
                obj.as_mut_ptr().cast(),
                obj.len() as u32,
                &mut err,
                &mut pos,
            )
        };
        if ok.as_bool() {
            Ok(())
        } else {
            // SAFETY: on failure the DLL points `err` at a static string.
            let msg = if err.is_null() { "?".into() } else { unsafe { std::ffi::CStr::from_ptr(err) }.to_string_lossy() };
            Err(format!("{msg} at {pos}: {filter}"))
        }
    }

    #[test]
    fn every_filter_compiles_even_at_its_largest() {
        // The default link and three others, each with the most IPv6
        // addresses the monitor ever keeps (pinned ones included).
        let many = |base: u16| -> Vec<std::net::Ipv6Addr> {
            (0..crate::links::MAX_V6_PER_LINK_PINNED as u16 - 1).map(|i| std::net::Ipv6Addr::new(0x2001, base, 0, 0, 0, 0, 0, i + 1)).collect()
        };
        let mut eth = link("eth", 7, Some("192.168.1.20"), Some("2001:db8::ffff"), true);
        eth.v4_prefix = 24;
        eth.v6_other = many(0xdb8);
        let mut links = vec![eth];
        for (n, b) in [(1u8, 0xa1u16), (2, 0xa2), (3, 0xa3)] {
            let mut l = link(&format!("l{n}"), 10 + u32::from(n), Some(&format!("10.{n}.0.2")), Some(&format!("2001:{b:x}::ffff")), false);
            l.v6_other = many(b);
            links.push(l);
        }
        let f = build_filters_for(&links, &Ports { left: (1..=100).collect(), ..Ports::default() });
        compile(f.outbound.as_deref().unwrap(), WinDivertLayer::Network).unwrap();
        compile(f.inbound.as_deref().unwrap(), WinDivertLayer::Network).unwrap();
        compile(socket::FILTER, WinDivertLayer::Socket).unwrap();
        // The helper does reject a bad filter.
        assert!(compile("outbound and ip.Nonsense == 1", WinDivertLayer::Network).is_err());
    }

    #[test]
    fn filters_change_when_a_temporary_address_appears() {
        let eth = link("eth", 7, Some("192.168.1.20"), Some("2001:db8::1"), true);
        let tether = link("tether", 16, Some("172.20.10.2"), None, false);
        let before = build_filters(&[eth.clone(), tether.clone()]);
        let mut eth2 = eth;
        eth2.v6_other = vec!["2001:db8::1".parse().unwrap()];
        eth2.v6 = Some("2001:db8::dddd".parse().unwrap());
        let after = build_filters(&[eth2, tether]);
        assert_ne!(before.outbound, after.outbound);
        assert!(after.outbound.unwrap().contains("ipv6.SrcAddr == 2001:db8::dddd"));
    }

    #[test]
    fn filters_skip_unusable_links() {
        let mut down = link("tether", 16, Some("172.20.10.2"), None, false);
        down.up = false;
        let mut no_gw = link("lan", 17, Some("10.9.9.9"), None, false);
        no_gw.has_gateway = false;
        let links = vec![link("eth", 7, Some("192.168.1.20"), None, true), down, no_gw];
        let f = build_filters(&links);
        assert_eq!(f, Filters { outbound: None, inbound: None, default_if: 7 });
    }

    #[test]
    fn alone_the_default_link_is_captured_only_for_moved_games() {
        let mut eth = link("eth", 7, Some("192.168.1.20"), Some("2001:db8::20"), true);
        eth.v4_prefix = 24;
        let links = [eth];
        let udp = |sport| build_v4_udp(HOME, "155.133.1.1", sport, 27020, b"x");
        let tcp = build_v4_tcp(HOME, "155.133.1.1", 27015, 443, b"");
        assert!(!outbound_filter_matches(&links, &Ports::default(), &udp(27015)));
        for (held, other) in [(vec![27015, 27016], false), ((27000..27100).collect(), true)] {
            let held = Ports { held, ..Ports::default() };
            assert!(outbound_filter_matches(&links, &held, &udp(27015)));
            assert_eq!(outbound_filter_matches(&links, &held, &udp(50000)), other, "a long list");
            assert!(!outbound_filter_matches(&links, &held, &tcp));
            assert!(!outbound_filter_matches(&links, &held, &build_v4_udp(HOME, "192.168.1.1", 27015, 53, b"x")));
            for (port, caught) in [(47001, true), (27015, false)] {
                let answer = build_v4_udp("155.133.1.1", HOME, 27020, port, b"x");
                assert_eq!(inbound_filter_matches(&links, &held, &answer), caught);
            }
        }
        // The longest there can be: every address and port.
        let mut eth = links[0].clone();
        eth.v6_other = (1..crate::links::MAX_V6_PER_LINK_PINNED as u16).map(|i| std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 1, i)).collect();
        let f = build_filters_for(&[eth], &Ports { held: (1..=HELD_MAX as u16).collect(), ..Ports::default() });
        compile(f.outbound.as_deref().unwrap(), WinDivertLayer::Network).unwrap();
        compile(f.inbound.as_deref().unwrap(), WinDivertLayer::Network).unwrap();
    }

    #[test]
    fn filters_empty_without_default_link() {
        let links = vec![link("tether", 16, Some("172.20.10.2"), None, false)];
        assert_eq!(build_filters(&links), Filters::default());
    }

    #[test]
    fn ip_packet_len_splits_batches() {
        let a = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hello");
        let b = build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"xyz");
        let mut buf = a.clone();
        buf.extend_from_slice(&b);
        assert_eq!(ip_packet_len(&buf), Some(a.len()));
        assert_eq!(ip_packet_len(&buf[a.len()..]), Some(b.len()));
        assert_eq!(ip_packet_len(&a[..a.len() - 1]), None);
        assert_eq!(ip_packet_len(&[]), None);
        assert_eq!(ip_packet_len(&[0x55; 40]), None);
    }

    /// A v4 TCP packet whose IP total length says 0, as a large-send
    /// (LSO/TSO) packet can carry: the stack leaves it for the NIC to fill.
    fn lso_like(payload: usize) -> Vec<u8> {
        let mut p = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, &vec![0xAB; payload]);
        p[2] = 0;
        p[3] = 0;
        p
    }

    #[test]
    fn split_batch_back_to_back() {
        let a = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hello");
        let b = build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"xyz");
        let c = build_v4_udp("192.168.1.20", "8.8.8.8", 7000, 53, b"q");
        let buf = [a.clone(), b.clone(), c.clone()].concat();
        assert_eq!(split_batch(&buf, 3), vec![a.len(), b.len(), c.len()]);
        assert_eq!(split_batch(&[], 0), Vec::<usize>::new());
    }

    #[test]
    fn split_batch_single_packet_uses_driver_length() {
        // One packet: the driver's byte count is exact whatever the header says.
        let big = lso_like(3000);
        assert_eq!(split_batch(&big, 1), vec![big.len()]);
        // Last packet of a batch also gets all remaining bytes.
        let a = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        let buf = [a.clone(), big.clone()].concat();
        assert_eq!(split_batch(&buf, 2), vec![a.len(), big.len()]);
    }

    #[test]
    fn split_batch_reports_undelimitable_rest() {
        // A large-send packet in the middle cannot be delimited: it and every
        // packet after it are reported missing (the router then logs, counts
        // them as lost and drops to single-packet receives).
        let a = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        let big = lso_like(3000);
        let c = build_v4_udp("192.168.1.20", "8.8.8.8", 7000, 53, b"q");
        let buf = [a.clone(), big, c].concat();
        assert_eq!(split_batch(&buf, 3), vec![a.len()]);
    }

    #[test]
    fn split_batch_short_data_stops() {
        let a = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        // Driver says 3 packets but only one is there.
        assert_eq!(split_batch(&a, 3), vec![a.len()]);
        assert_eq!(split_batch(&a, 1), vec![a.len()]);
    }

    #[test]
    fn if_memo_round_trips() {
        let m = IfMemo::new(7);
        assert_eq!(m.get(false), (7, 0));
        m.remember(true, (12, 3));
        assert_eq!(m.get(true), (12, 3));
        assert_eq!(m.get(false), (7, 0));
    }

    // ---- outbound decision (no WinDivert) ----

    const HOME: &str = "192.168.1.20";

    fn shared_eth_tether() -> Shared {
        Shared::new(vec![
            link("eth", 7, Some(HOME), None, true),
            link("tether", 16, Some("172.20.10.2"), None, false),
        ])
    }

    fn syn(sport: u16) -> Vec<u8> {
        let mut p = build_v4_tcp_flags(
            HOME,
            "1.1.1.1",
            sport,
            443,
            crate::packet::TcpFlags { syn: true, ..Default::default() },
            b"",
        );
        p[20 + 13] &= !0x10; // the builder sets ACK; a connect SYN has none
        p
    }

    /// Runs `decide_outbound` on its own thread; a deadlock fails the test
    /// after 2 s instead of hanging it.
    fn decide_with_timeout(shared: Arc<Shared>, p: Arc<PendingBox<u32>>, pkt: Vec<u8>) -> Step<u32> {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut pkt = pkt;
            let stats = Stats::default();
            let _ = tx.send(decide_outbound(&shared, &p, &stats, &mut pkt, &7u32, Instant::now()));
        });
        rx.recv_timeout(Duration::from_secs(2)).expect("decide_outbound deadlocked (or panicked)")
    }

    #[test]
    fn unknown_syn_is_held_without_deadlock() {
        // Regression: the flows guard from the classify scrutinee lived into
        // the hold arm, which locked flows again → self-deadlock on the first
        // unknown SYN/UDP packet.
        let shared = Arc::new(shared_eth_tether());
        let p = Arc::new(PendingBox::<u32>::new());
        assert_eq!(decide_with_timeout(shared.clone(), p.clone(), syn(50000)), Step::Held { notify: true });
        // Afterwards both locks are free again.
        assert_eq!(p.lock().len(), 1);
        assert!(shared.flows.try_lock().is_ok());
        // A second packet of the same flow queues behind the first.
        assert_eq!(decide_with_timeout(shared, p.clone(), syn(50000)), Step::Held { notify: false });
        assert_eq!(p.lock().len(), 2);
    }

    #[test]
    fn unknown_udp_is_held_and_known_flow_passes() {
        let shared = Arc::new(shared_eth_tether());
        let p = Arc::new(PendingBox::<u32>::new());
        let udp = build_v4_udp(HOME, "8.8.8.8", 7000, 53, b"q");
        assert_eq!(decide_with_timeout(shared.clone(), p.clone(), udp), Step::Held { notify: true });
        let k = outbound_tuple(&build_v4_tcp(HOME, "1.1.1.1", 50001, 443, b"")).unwrap();
        shared.flows.lock().unwrap().insert(k, crate::flow::Route::Default, Instant::now());
        let data = build_v4_tcp(HOME, "1.1.1.1", 50001, 443, b"x");
        assert_eq!(decide_with_timeout(shared, p, data), Step::Emit(Action::Pass));
    }

    #[test]
    fn full_queue_emits_without_deadlock() {
        let shared = Arc::new(shared_eth_tether());
        let p = Arc::new(PendingBox::<u32>::new());
        {
            let mut q = p.lock();
            let mut t = shared.flows.lock().unwrap();
            for i in 0..logic::PENDING_CAP {
                let pkt = build_v4_udp(HOME, "9.9.9.9", 1000 + i as u16, 53, b"");
                assert!(matches!(q.admit(&mut t, pkt, 0, Instant::now(), &|_| None), Admit::Held));
            }
            p.len.store(q.len(), Ordering::Release);
        }
        match decide_with_timeout(shared, p, syn(50002)) {
            Step::EmitOwned(_, 7, Action::Pass) => {}
            other => panic!("expected an owned Pass, got {other:?}"),
        }
    }

    #[test]
    fn redirected_lso_and_unrewritable_packets_never_pass_unchanged() {
        use crate::flow::Route;
        let shared = shared_eth_tether();
        let p = PendingBox::<u32>::new();
        let stats = Stats::default();
        let now = Instant::now();
        let tether = LinkId("tether".into());
        let k = outbound_tuple(&build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"")).unwrap();
        shared.flows.lock().unwrap().insert(
            k,
            Route::Redirect { link: tether.clone(), rewritten_local: "172.20.10.2".parse().unwrap() },
            now,
        );
        // LSO-style upload packet (IP length 0): rewritten and sent out the tether.
        let mut big = lso_like(20_000);
        assert_eq!(decide_outbound(&shared, &p, &stats, &mut big, &0u32, now), Step::Emit(Action::Send { if_index: Some(16) }));
        assert_eq!(outbound_tuple(&big).unwrap().local.ip().to_string(), "172.20.10.2");
        // A packet of a redirected flow that cannot be rewritten: dropped and counted.
        let k2 = outbound_tuple(&build_v4_tcp(HOME, "1.1.1.1", 50001, 443, b"")).unwrap();
        shared.flows.lock().unwrap().insert(
            k2,
            Route::Redirect { link: tether, rewritten_local: "2001:db8::2".parse().unwrap() },
            now,
        );
        let mut bad = build_v4_tcp(HOME, "1.1.1.1", 50001, 443, b"x");
        assert_eq!(decide_outbound(&shared, &p, &stats, &mut bad, &0u32, now), Step::Emit(Action::Drop));
        let snap = stats.take();
        assert_eq!((snap.rewritten, snap.dropped, snap.passed), (1, 1, 0));
        assert!(snap.to_string().contains("dropped=1"));
    }

    // ---- batch send (I5) ----

    /// Records sends; fails every batch with `batch_err` if set, and any
    /// single send of a packet of length `bad_len`.
    struct FakeInject {
        batch_err: Option<i32>,
        bad_len: usize,
        batches: RefCell<Vec<usize>>,
        ones: RefCell<Vec<Vec<u8>>>,
    }

    impl FakeInject {
        fn new(batch_err: Option<i32>, bad_len: usize) -> FakeInject {
            FakeInject { batch_err, bad_len, batches: RefCell::new(Vec::new()), ones: RefCell::new(Vec::new()) }
        }
    }

    impl Inject for FakeInject {
        fn send_batch(&self, _buf: &[u8], addrs: &[WINDIVERT_ADDRESS]) -> io::Result<()> {
            self.batches.borrow_mut().push(addrs.len());
            self.batch_err.map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(c)))
        }

        fn send_one(&self, pkt: &[u8], _addr: &WINDIVERT_ADDRESS) -> io::Result<()> {
            if pkt.len() == self.bad_len {
                return Err(io::Error::from_raw_os_error(1232));
            }
            self.ones.borrow_mut().push(pkt.to_vec());
            Ok(())
        }
    }

    fn batch_of(pkts: &[Vec<u8>]) -> OutBatch {
        let memo = IfMemo::new(7);
        let mut b = OutBatch::new(16);
        for p in pkts {
            let mut p = p.clone();
            b.push(&mut p, &WINDIVERT_ADDRESS::default(), Action::Pass, &memo);
        }
        b
    }

    fn three() -> Vec<Vec<u8>> {
        vec![
            build_v4_udp(HOME, "9.9.9.9", 27015, 27015, b"game"),
            build_v4_tcp(HOME, "1.1.1.1", 50000, 443, b"a-bad-packet!"),
            build_v4_udp(HOME, "9.9.9.9", 27015, 27015, b"game2"),
        ]
    }

    #[test]
    fn batch_send_ok_is_one_call() {
        let st = DirStats::default();
        let f = FakeInject::new(None, 0);
        let mut b = batch_of(&three());
        b.flush(&f, "test", &st);
        assert_eq!(*f.batches.borrow(), vec![3]);
        assert!(f.ones.borrow().is_empty());
        assert_eq!(st.send_errors.load(Ordering::Relaxed), 0);
        // The batch is reusable afterwards.
        assert!(b.addrs.is_empty() && b.bytes.is_empty() && b.lens.is_empty() && b.delimited);
    }

    #[test]
    fn batch_with_one_refused_packet_is_not_resent() {
        // Review N6: the driver injects the rest of a batch after a packet
        // the stack refuses, so resending them all would duplicate them.
        for code in [1232, 87, 1168, 0x1234] {
            let st = DirStats::default();
            let f = FakeInject::new(Some(code), 0);
            let mut b = batch_of(&three());
            b.flush(&f, "test", &st);
            assert_eq!(*f.batches.borrow(), vec![3]);
            assert!(f.ones.borrow().is_empty(), "error {code}: nothing sent twice");
            assert_eq!(st.send_errors.load(Ordering::Relaxed), 1);
            assert_eq!(st.batch_errors.load(Ordering::Relaxed), 1);
            assert!(b.addrs.is_empty() && b.bytes.is_empty());
        }
    }

    #[test]
    fn batch_cut_short_is_resent_packet_by_packet_and_only_the_bad_one_is_lost() {
        let pkts = three();
        let st = DirStats::default();
        let f = FakeInject::new(Some(1450), pkts[1].len());
        let mut b = batch_of(&pkts);
        b.flush(&f, "test", &st);
        assert_eq!(*f.batches.borrow(), vec![3]);
        // Both game packets still went out, in order; only the bad one failed.
        assert_eq!(*f.ones.borrow(), vec![pkts[0].clone(), pkts[2].clone()]);
        assert_eq!(st.send_errors.load(Ordering::Relaxed), 1);
        assert_eq!(st.batch_errors.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn undelimitable_packet_makes_the_batch_go_one_by_one() {
        // A large-send packet (IP length 0) cannot be split out of a batch
        // by the driver, so nothing is batched with it.
        let pkts = vec![three()[0].clone(), lso_like(5000), three()[2].clone()];
        let st = DirStats::default();
        let f = FakeInject::new(None, 0);
        let mut b = batch_of(&pkts);
        assert!(!b.delimited);
        b.flush(&f, "test", &st);
        assert!(f.batches.borrow().is_empty());
        assert_eq!(*f.ones.borrow(), pkts);
        assert_eq!(st.send_errors.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn single_packet_uses_a_single_send() {
        let st = DirStats::default();
        let f = FakeInject::new(Some(1450), 0);
        let mut b = batch_of(&three()[..1]);
        b.flush(&f, "test", &st);
        assert!(f.batches.borrow().is_empty());
        assert_eq!(f.ones.borrow().len(), 1);
        assert_eq!(st.batch_errors.load(Ordering::Relaxed), 0);
        // An empty flush sends nothing.
        b.flush(&f, "test", &st);
        assert_eq!(f.ones.borrow().len(), 1);
    }

    // ---- fail-open ----

    /// Counts `shut` (both directions) and `shut_recv` calls.
    #[derive(Default)]
    struct FakeHandle(AtomicUsize, AtomicUsize);

    impl Shut for FakeHandle {
        fn shut(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn shut_recv(&self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    // ---- bounded stops (no WinDivert: fake handle, fake threads) ----

    /// A mutex held by the test; threads that lock it are "stuck".
    fn held_lock() -> (&'static Mutex<()>, MutexGuard<'static, ()>) {
        let m: &'static Mutex<()> = Box::leak(Box::new(Mutex::new(())));
        (m, m.lock().unwrap())
    }

    /// A worker whose receive thread ends when `stopping` is set, and whose
    /// receive thread instead blocks on `stuck_on` if given.
    fn fake_worker(fail: &Arc<FailOpen>, stuck_on: Option<&'static Mutex<()>>) -> (Worker, Arc<FakeHandle>) {
        let h = fake(fail);
        let stopping = Arc::new(AtomicBool::new(false));
        let (s, owned) = (stopping.clone(), h.clone());
        let recv = thread::spawn(move || {
            let _owned = owned; // like a real thread's Arc<Handle>
            if let Some(m) = stuck_on {
                let _g = m.lock();
            }
            while !s.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
        });
        let w = Worker {
            name: "test",
            handle: h.clone(),
            stopping,
            fail: fail.clone(),
            recv: Some(recv),
            hold: None,
        };
        (w, h)
    }

    #[test]
    fn worker_stop_joins_a_healthy_thread_without_tripping() {
        let fail = Arc::new(FailOpen::new());
        let (w, h) = fake_worker(&fail, None);
        assert!(w.stop(Instant::now() + Duration::from_secs(5)));
        assert_eq!(h.1.load(Ordering::SeqCst), 1, "shut down for receive");
        assert_eq!(h.0.load(Ordering::SeqCst), 0, "not shut down for send");
        assert!(!fail.is_tripped());
    }

    #[test]
    fn worker_stop_gives_up_on_a_thread_blocked_on_a_held_mutex_and_fails_open() {
        let fail = Arc::new(FailOpen::new());
        let (m, held) = held_lock();
        let (w, h) = fake_worker(&fail, Some(m));
        let t0 = Instant::now();
        assert!(!w.stop(Instant::now() + Duration::from_millis(100)));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(fail.is_tripped());
        assert!(fail.reason().unwrap().contains("did not stop within"), "{:?}", fail.reason());
        assert_eq!(h.0.load(Ordering::SeqCst), 1, "every handle shut down");
        // The detached thread still owns the handle (leaked until it ends).
        assert_eq!(Arc::strong_count(&h), 2);
        drop(held);
    }

    fn fake_ctx(shared: Arc<Shared>, fail: Arc<FailOpen>) -> Ctx {
        Ctx {
            shared,
            memo: Arc::new(IfMemo::new(0)),
            fail,
            stats: Arc::new(Stats::default()),
            watch: Arc::new(Watch::new(Instant::now())),
            opts: RouterOptions::default(),
        }
    }

    fn fake_inner(workers: Vec<Worker>, fail: Arc<FailOpen>) -> Arc<Inner> {
        let ctx = fake_ctx(Arc::new(Shared::new(Vec::new())), fail);
        let mut it = workers.into_iter();
        let state = State { filters: Filters::default(), out: it.next(), inb: it.next() };
        Arc::new(Inner { ctx, state: Mutex::new(state) })
    }

    #[test]
    fn stop_all_twice_concurrently_stops_each_worker_once() {
        let fail = Arc::new(FailOpen::new());
        let (a, ha) = fake_worker(&fail, None);
        let (b, hb) = fake_worker(&fail, None);
        let inner = fake_inner(vec![a, b], fail.clone());
        let i2 = inner.clone();
        let t = thread::spawn(move || i2.stop_all("closer"));
        inner.stop_all("drop");
        t.join().unwrap();
        assert_eq!(ha.1.load(Ordering::SeqCst), 1);
        assert_eq!(hb.1.load(Ordering::SeqCst), 1);
        assert!(!fail.is_tripped());
        // Only the stopped workers' last Arcs are gone: nothing else owned them.
        assert_eq!(Arc::strong_count(&ha), 1);
    }

    #[test]
    fn stop_all_with_the_state_lock_held_returns_and_fails_open() {
        let fail = Arc::new(FailOpen::new());
        let (a, ha) = fake_worker(&fail, None);
        let inner = fake_inner(vec![a], fail.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let i2 = inner.clone();
        let holder = thread::spawn(move || {
            let _st = i2.state.lock().unwrap();
            tx.send(()).unwrap();
            let _ = go_rx.recv();
        });
        rx.recv().unwrap();
        let t0 = Instant::now();
        inner.stop_all("drop");
        assert!(t0.elapsed() < STOP_WAIT + Duration::from_secs(1), "{:?}", t0.elapsed());
        assert!(fail.is_tripped());
        assert_eq!(ha.0.load(Ordering::SeqCst), 1, "handle shut down");
        go_tx.send(()).unwrap();
        holder.join().unwrap();
        // The closer of a later trip would find the worker and stop it.
        inner.stop_all("closer");
        assert_eq!(ha.1.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn idle_hold_thread_notices_stop_without_a_wakeup() {
        // M1: the hold loop's wait is timed, so a stop flag set with no
        // notify (a lost wake-up) still ends it.
        let p: Arc<PendingBox<u32>> = Arc::new(PendingBox::new());
        let p2 = p.clone();
        let t = thread::spawn(move || p2.wait_for_work(&|| false));
        thread::sleep(Duration::from_millis(20));
        p.stop.store(true, Ordering::Release); // no notify
        let r = deadline::join_within(t, Duration::from_secs(2)).expect("hold wait ended");
        assert!(!r.unwrap(), "stopped, not woken for work");
    }

    // ---- hold loop (reviews #16, #20, diag m1) ----

    /// A first packet of an undecided flow in `p`, held "from the future" so
    /// it never times out while a test runs.
    fn hold_undecided(shared: &Shared, p: &PendingBox<u32>, sport: u16) -> FiveTuple {
        let pkt = syn(sport);
        let k = outbound_tuple(&pkt).unwrap();
        let later = Instant::now() + Duration::from_secs(60);
        let mut q = p.lock();
        assert!(matches!(q.admit(&mut shared.flows(), pkt, 0, later, &|_| None), Admit::Held));
        p.len.store(q.len(), Ordering::Release);
        k
    }

    /// Releases like `PendingBox::release`, recording `flush` and actions.
    fn test_release(shared: &Shared, p: &PendingBox<u32>, flush: bool, log: &mut Vec<(bool, Vec<Action>)>) {
        let mut q = p.lock();
        let out = q.release(&mut shared.flows(), Instant::now(), flush, &|id| shared.if_index_of(id));
        q.sent(out.iter().map(|(h, _)| h.key()));
        p.len.store(q.len(), Ordering::Release);
        drop(q);
        log.push((flush, out.into_iter().map(|(_, a)| a).collect()));
    }

    #[test]
    fn a_stopping_hold_thread_still_waits_for_decisions_then_ends() {
        let shared = shared_eth_tether();
        let p = PendingBox::<u32>::new();
        let k = hold_undecided(&shared, &p, 50100);
        p.stop.store(true, Ordering::Release); // a filter swap stops this worker
        let prog = Watch::new(Instant::now()).track("divert-hold");
        let mut log = Vec::new();
        let why = hold_loop(&p, &prog, &|| false, &mut |flush| {
            test_release(&shared, &p, flush, &mut log);
            if log.len() == 1 {
                // The engine (still running) decides the flow meanwhile.
                shared.flows().insert(
                    k,
                    crate::flow::Route::Redirect {
                        link: LinkId("tether".into()),
                        rewritten_local: "172.20.10.2".parse().unwrap(),
                    },
                    Instant::now(),
                );
            }
        });
        assert_eq!(why, "queue drained after stop");
        assert!(log.iter().all(|(flush, _)| !flush), "never flushed as Default: {log:?}");
        assert_eq!(log[0].1, vec![], "first round: still undecided, kept");
        assert_eq!(log.last().unwrap().1, vec![Action::Send { if_index: Some(16) }], "then sent on its route");
    }

    #[test]
    fn after_a_trip_the_hold_thread_flushes_and_ends_without_a_stop() {
        let shared = shared_eth_tether();
        let p = PendingBox::<u32>::new();
        hold_undecided(&shared, &p, 50101);
        let prog = Watch::new(Instant::now()).track("divert-hold");
        let mut log = Vec::new();
        let why = hold_loop(&p, &prog, &|| true, &mut |flush| test_release(&shared, &p, flush, &mut log));
        assert_eq!(why, "fail-open tripped");
        assert_eq!(log, vec![(true, vec![Action::Pass])]);
        // An idle one ends too (diag m1: nobody may ever set its stop flag).
        let t0 = Instant::now();
        assert_eq!(hold_loop(&p, &prog, &|| true, &mut |_| panic!("nothing to release")), "fail-open tripped");
        assert!(t0.elapsed() < HOLD_POLL * 2);
    }

    #[test]
    fn without_a_hold_thread_the_receive_thread_flushes_the_queue_at_its_end() {
        let shared = shared_eth_tether();
        let p = PendingBox::<u32>::new();
        hold_undecided(&shared, &p, 50103);
        let mut log = Vec::new();
        p.finish_receiving(&mut |flush| test_release(&shared, &p, flush, &mut log));
        assert!(log.is_empty(), "the hold thread's job");
        p.no_hold.store(true, Ordering::Release);
        p.finish_receiving(&mut |flush| test_release(&shared, &p, flush, &mut log));
        assert_eq!(log, vec![(true, vec![Action::Pass])]);
        p.finish_receiving(&mut |_| panic!("nothing left"));
    }

    struct PanicInject;

    impl Inject for PanicInject {
        fn send_batch(&self, _: &[u8], _: &[WINDIVERT_ADDRESS]) -> io::Result<()> {
            unreachable!()
        }

        fn send_one(&self, _: &[u8], _: &WINDIVERT_ADDRESS) -> io::Result<()> {
            panic!("send blew up")
        }
    }

    #[test]
    fn released_flows_leave_in_flight_even_if_a_send_panics() {
        let ctx = fake_ctx(Arc::new(shared_eth_tether()), Arc::new(FailOpen::new()));
        let p = PendingBox::new();
        let pkt = syn(50102);
        let k = outbound_tuple(&pkt).unwrap();
        {
            let mut q = p.lock();
            let a = q.admit(&mut ctx.shared.flows(), pkt, WINDIVERT_ADDRESS::default(), Instant::now(), &|_| None);
            assert!(matches!(a, Admit::Held));
            p.len.store(q.len(), Ordering::Release);
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.release(&ctx, &PanicInject, true)));
        assert!(r.is_err());
        assert!(!p.lock().contains(&k), "later packets of the flow must not wait behind it for ever");
        assert_eq!(p.len.load(Ordering::Acquire), 0);
    }

    #[test]
    fn the_watchdog_skips_a_check_after_oversleeping() {
        // Review #31: after a suspend (or starvation) every busy thread looks stuck.
        assert!(woke_on_time(WATCH_EVERY, STUCK_AFTER));
        assert!(woke_on_time(WATCH_EVERY + STUCK_AFTER / 2, STUCK_AFTER));
        assert!(!woke_on_time(WATCH_EVERY + STUCK_AFTER, STUCK_AFTER));
        assert!(!woke_on_time(Duration::from_secs(3600), STUCK_AFTER));
    }

    // ---- watchdog ----

    #[test]
    fn stuck_for_decision() {
        let limit = Duration::from_secs(1);
        assert_eq!(stuck_for(0, 10_000_000, limit), None, "idle is never stuck");
        // Busy since t=1 s (stored as 1 + µs).
        assert_eq!(stuck_for(1 + 1_000_000, 1_500_000, limit), None, "busy 0.5 s");
        assert_eq!(stuck_for(1 + 1_000_000, 2_000_000, limit), None, "exactly the limit");
        assert_eq!(stuck_for(1 + 1_000_000, 2_200_000, limit), Some(Duration::from_millis(1200)));
        // Busy since the epoch itself (stored as 1).
        assert_eq!(stuck_for(1, 1_500_000, limit), Some(Duration::from_millis(1500)));
        // Clock oddities never underflow.
        assert_eq!(stuck_for(5_000_000, 1_000, limit), None);
    }

    #[test]
    fn watch_check_finds_the_busy_thread_and_forgets_dead_ones() {
        let epoch = Instant::now().checked_sub(Duration::from_secs(10)).unwrap();
        let w = Watch::new(epoch);
        let idle = w.track("divert-in");
        let busy = w.track("divert-out");
        busy.busy_since_us.store(1 + 1_000_000, Ordering::Release); // since epoch + 1 s
        let (name, d) = w.check(Instant::now(), STUCK_AFTER).expect("stuck");
        assert_eq!(name, "divert-out");
        assert!(d >= Duration::from_secs(8), "{d:?}");
        busy.end();
        assert_eq!(w.check(Instant::now(), STUCK_AFTER), None);
        drop((idle, busy));
        let _x = w.track("divert-hold");
        assert_eq!(w.list.lock().unwrap().len(), 1);
    }

    #[test]
    fn watchdog_trips_fail_open_on_a_stuck_thread() {
        let fail = Arc::new(FailOpen::new());
        let h = fake(&fail);
        let closed = closer_flag(&fail);
        let watch = Arc::new(Watch::new(Instant::now()));
        let stuck = watch.track("divert-out");
        stuck.begin(); // and never ends: a deadlocked batch
        let (w, f) = (watch.clone(), fail.clone());
        let t = thread::spawn(move || w.run(&f, Duration::from_millis(50)));
        closed.recv_timeout(Duration::from_secs(5)).expect("fail-open closer ran");
        t.join().unwrap();
        assert_eq!(h.0.load(Ordering::SeqCst), 1, "handle shut down");
        assert!(fail.reason().unwrap().starts_with("watchdog: divert-out stuck for "), "{:?}", fail.reason());
    }

    #[test]
    fn watchdog_leaves_idle_threads_alone_and_stops_on_request() {
        let fail = Arc::new(FailOpen::new());
        let watch = Arc::new(Watch::new(Instant::now()));
        let p = watch.track("divert-in");
        p.begin();
        p.end();
        let (w, f) = (watch.clone(), fail.clone());
        let t = thread::spawn(move || w.run(&f, Duration::from_millis(50)));
        thread::sleep(Duration::from_millis(300));
        watch.shutdown();
        t.join().unwrap();
        assert_eq!(fail.reason(), None);
    }

    // ---- watchdog priority and trip order (final review N5) ----

    type SetPriority = dyn Fn(THREAD_PRIORITY) -> windows::core::Result<()>;

    #[test]
    fn watchdog_priority_is_at_least_the_packet_threads() {
        // (WATCHDOG_PRIORITY >= PACKET_PRIORITY is also a compile-time assertion.)
        assert_eq!(PACKET_PRIORITY, THREAD_PRIORITY_HIGHEST);
        assert_eq!(WATCHDOG_PRIORITY, THREAD_PRIORITY_TIME_CRITICAL);
    }

    #[test]
    fn watchdog_thread_asks_for_its_priority_first() {
        let asked = Mutex::new(Vec::new());
        let set = |p: THREAD_PRIORITY| -> windows::core::Result<()> {
            asked.lock().unwrap().push(p);
            Ok(())
        };
        let fail = FailOpen::new();
        let watch = Watch::new(Instant::now());
        watch.shutdown(); // run returns at once
        watchdog_main(&watch, &fail, STUCK_AFTER, &set);
        assert_eq!(*asked.lock().unwrap(), vec![WATCHDOG_PRIORITY]);
        assert_eq!(fail.reason(), None);
    }

    #[test]
    fn failed_priority_call_is_logged_and_the_watchdog_still_trips() {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        let refuse: &SetPriority = &|_| Err(windows::core::Error::from_hresult(E_ACCESSDENIED));
        assert!(!raise_priority_with("test", WATCHDOG_PRIORITY, refuse));
        assert!(raise_priority_with("test", PACKET_PRIORITY, &|_| Ok(())));

        let fail = Arc::new(FailOpen::new());
        let h = fake(&fail);
        let watch = Arc::new(Watch::new(Instant::now()));
        let stuck = watch.track("divert-out");
        stuck.begin();
        let (w, f) = (watch.clone(), fail.clone());
        let t = thread::spawn(move || {
            let refuse: &SetPriority = &|_| Err(windows::core::Error::from_hresult(E_ACCESSDENIED));
            watchdog_main(&w, &f, Duration::from_millis(50), refuse);
        });
        t.join().unwrap();
        assert_eq!(h.0.load(Ordering::SeqCst), 1, "tripped at normal priority");
        assert!(fail.reason().unwrap().starts_with("watchdog: divert-out stuck for "));
        stuck.end();
    }

    /// Records whether this thread's log lines were deferred (no file I/O)
    /// when the shutdown reached it.
    #[derive(Default)]
    struct DeferProbe(Mutex<Vec<bool>>);

    impl Shut for DeferProbe {
        fn shut(&self) {
            // A failed shutdown logs; that line must not hit the file yet.
            log_warn!("probe: shutdown");
            self.0.lock().unwrap().push(crate::logging::deferring());
        }

        fn shut_recv(&self) {}
    }

    fn this_thread_priority() -> i32 {
        use windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
        // SAFETY: pseudo-handle of this thread.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    /// Records the priority its `shut` ran at.
    #[derive(Default)]
    struct PriorityProbe(Mutex<Vec<i32>>);

    impl Shut for PriorityProbe {
        fn shut(&self) {
            self.0.lock().unwrap().push(this_thread_priority());
        }

        fn shut_recv(&self) {}
    }

    #[test]
    fn engine_side_holders_of_watchdog_locks_run_at_the_ceiling() {
        // Review R3: run where nothing else changed the priority.
        thread::spawn(|| {
            let normal = this_thread_priority();
            assert!(normal < WATCHDOG_PRIORITY.0);
            assert_eq!(at_ceiling(this_thread_priority), WATCHDOG_PRIORITY.0);
            assert_eq!(this_thread_priority(), normal, "restored");

            // A handle registered after the trip is shut inside the locked
            // section: it ran at the ceiling, and the priority came back.
            let fail = FailOpen::new();
            fail.trip("test".into());
            let probe = Arc::new(PriorityProbe::default());
            fail.register(Arc::downgrade(&probe) as Weak<dyn Shut>);
            assert_eq!(*probe.0.lock().unwrap(), vec![WATCHDOG_PRIORITY.0]);
            assert_eq!(this_thread_priority(), normal);

            // A panic inside still restores it.
            let r = std::panic::catch_unwind(|| at_ceiling(|| panic!("boom")));
            assert!(r.is_err());
            assert_eq!(this_thread_priority(), normal);

            let w = Watch::new(Instant::now());
            let _p = w.track("divert-out");
            assert_eq!(this_thread_priority(), normal);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn the_trip_reason_is_read_without_a_lock() {
        let fail = FailOpen::new();
        assert_eq!(fail.reason(), None);
        fail.tripped.store(true, Ordering::Release);
        assert_eq!(fail.reason().as_deref(), Some("fail-open tripped"), "tripped, reason not stored yet");
        let _ = fail.reason.set("why".into());
        assert_eq!(fail.reason().as_deref(), Some("why"));
    }

    #[test]
    fn trip_shuts_every_handle_before_writing_any_log_line() {
        let fail = FailOpen::new();
        let probes: Vec<Arc<DeferProbe>> = (0..2).map(|_| Arc::new(DeferProbe::default())).collect();
        for p in &probes {
            fail.register(Arc::downgrade(p) as Weak<dyn Shut>);
        }
        assert!(!crate::logging::deferring());
        fail.trip("watchdog: divert-out stuck for 1100 ms".into());
        for p in &probes {
            assert_eq!(*p.0.lock().unwrap(), vec![true], "shut with log lines deferred");
        }
        assert!(!crate::logging::deferring(), "lines are written after the shutdown");
        assert!(fail.shut_done.get().is_some());
    }

    #[test]
    fn trip_on_a_deferring_packet_thread_keeps_its_deferral() {
        let fail = FailOpen::new();
        let p = Arc::new(DeferProbe::default());
        fail.register(Arc::downgrade(&p) as Weak<dyn Shut>);
        crate::logging::defer_begin(); // a packet thread inside a batch
        fail.trip("divert-out thread returned".into());
        assert_eq!(*p.0.lock().unwrap(), vec![true]);
        assert!(crate::logging::deferring(), "the batch's deferral is the batch's to end");
        crate::logging::defer_end();
    }

    #[test]
    fn captured_at_errs_early_never_late() {
        let now = Instant::now();
        assert_eq!(instant_before(now, Duration::from_millis(5)) + Duration::from_millis(5), now);
        assert_eq!(instant_before(now, Duration::from_secs(u64::MAX / 4)), now, "unrepresentable: now");
        // A timestamp taken now converts to no later than the call returns.
        let mut ts = 0i64;
        // SAFETY: valid out pointer.
        let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut ts) };
        assert!(captured_at(ts) <= Instant::now());
        let before = Instant::now();
        let mut ts2 = 0i64;
        // SAFETY: valid out pointer.
        let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut ts2) };
        assert!(captured_at(ts2) >= before.checked_sub(Duration::from_millis(50)).unwrap());
        // No timestamp: well in the past (handled as late), not boot time.
        let before = Instant::now();
        let at = captured_at(0);
        assert!(at <= before.checked_sub(Duration::from_secs(59)).unwrap());
        assert!(at >= before.checked_sub(Duration::from_secs(61)).unwrap());
    }

    #[test]
    fn outbound_sources_match_the_outbound_filter() {
        let mut w = link("{W}", 5, Some("192.168.1.20"), Some("2001:db8::20"), true);
        w.v6_other = vec!["2001:db8::77".parse().unwrap()];
        let t = link("{T}", 16, Some("172.20.10.2"), None, false);
        let all = [w.clone(), t.clone()];
        let srcs = outbound_sources(&all);
        assert_eq!(srcs, w.addrs().collect::<Vec<_>>());
        let f = build_filters(&all).outbound.unwrap();
        for a in &srcs {
            assert!(f.contains(&a.to_string()), "{a} not in {f}");
        }
        // No other usable link: no outbound handle, nothing captured.
        assert!(outbound_sources(&[w.clone()]).is_empty());
        assert_eq!(build_filters(&[w.clone()]).outbound, None);
        let mut down = t;
        down.up = false;
        assert!(outbound_sources(&[w, down]).is_empty());
    }

    fn fake(fail: &FailOpen) -> Arc<FakeHandle> {
        let h = Arc::new(FakeHandle::default());
        fail.register(Arc::downgrade(&h) as Weak<dyn Shut>);
        h
    }

    fn closer_flag(fail: &FailOpen) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        fail.set_closer(Box::new(move || {
            let _ = tx.send(());
        }));
        rx
    }

    #[test]
    fn panicking_thread_trips_and_shuts_every_handle() {
        let fail = Arc::new(FailOpen::new());
        let (a, b) = (fake(&fail), fake(&fail));
        let closed = closer_flag(&fail);
        let stopping = Arc::new(AtomicBool::new(false));
        let (f, s) = (fail.clone(), stopping.clone());
        let t = thread::spawn(move || {
            let _g = ThreadGuard::new("divert-hold", &s, &f);
            panic!("boom");
        });
        assert!(t.join().is_err());
        assert_eq!(a.0.load(Ordering::SeqCst), 1);
        assert_eq!(b.0.load(Ordering::SeqCst), 1);
        assert!(fail.reason().unwrap().contains("divert-hold thread panicked"));
        closed.recv_timeout(Duration::from_secs(5)).expect("closer ran");
    }

    #[test]
    fn error_exit_trips_with_reason() {
        let fail = Arc::new(FailOpen::new());
        let a = fake(&fail);
        let stopping = Arc::new(AtomicBool::new(false));
        {
            let g = ThreadGuard::new("divert-out", &stopping, &fail);
            g.set_exit("recv error: boom (os error 6)".into());
        }
        assert_eq!(a.0.load(Ordering::SeqCst), 1);
        assert_eq!(fail.reason().unwrap(), "divert-out thread recv error: boom (os error 6)");
    }

    #[test]
    fn requested_stop_does_not_trip() {
        let fail = Arc::new(FailOpen::new());
        let a = fake(&fail);
        let stopping = Arc::new(AtomicBool::new(false));
        {
            let g = ThreadGuard::new("divert-in", &stopping, &fail);
            stopping.store(true, Ordering::Release);
            g.set_exit("handle shut down and drained".into());
        }
        assert_eq!(a.0.load(Ordering::SeqCst), 0);
        assert_eq!(fail.reason(), None);
    }

    #[test]
    fn trips_once_and_late_handles_are_shut_at_once() {
        let fail = Arc::new(FailOpen::new());
        let a = fake(&fail);
        let closed = closer_flag(&fail);
        fail.trip("first".into());
        fail.trip("second".into());
        assert_eq!(a.0.load(Ordering::SeqCst), 1, "shut once");
        assert_eq!(fail.reason().unwrap(), "first");
        closed.recv_timeout(Duration::from_secs(5)).expect("closer ran");
        assert!(closed.recv_timeout(Duration::from_millis(50)).is_err(), "closer runs once");
        // A handle opened after the trip (a racing swap) is shut immediately.
        let late = fake(&fail);
        assert_eq!(late.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dropped_handles_are_forgotten() {
        let fail = FailOpen::new();
        drop(fake(&fail));
        let _b = fake(&fail);
        assert_eq!(fail.handles.lock().unwrap().len(), 1);
    }

    #[test]
    fn stats_snapshot_resets() {
        let s = Stats::default();
        add(&s.out.pkts, 5);
        max(&s.max_held, 3);
        max(&s.max_held, 2);
        let snap = s.take();
        assert_eq!((snap.out_pkts, snap.max_held), (5, 3));
        assert_eq!(s.take(), StatsSnapshot::default());
        assert!(snap.to_string().starts_with("out: pkts=5 "));
    }
}
