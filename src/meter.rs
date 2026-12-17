//! Which program sends and receives how much, as Windows reports it.
//!
//! Windows' network code can tell of everything it sends and receives: the
//! process, the size and both addresses (the event provider
//! Microsoft-Windows-Kernel-Network). [`Meter`] listens to that. It only
//! counts: no packet is held, changed or looked into, and WinDivert is not
//! used, so it also works in Anti-cheat mode.
//!
//! The addresses are those the program sees. For a connection that the router
//! redirects that is the default link's, so the flow table has to say where
//! it really goes. Headers and repeated packets are not in the sizes: the sum
//! is a little less than what the adapter counts.

use crate::net::Proto;
use crate::{deadline, log_warn};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2,
    OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace,
    StartTraceW, TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, PCWSTR, PWSTR, w};

const KERNEL_NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
/// Its events about IPv4 and about IPv6.
const KEYWORDS: u64 = 0x10 | 0x20;
/// Windows keeps a listener by this name until it is stopped, even if the
/// program that started it is gone.
const NAME: PCWSTR = w!("LanControl data per app");
/// At most this many different connections are kept between two calls of
/// [`Meter::take`], in case nobody calls it.
const MAX_KEPT: usize = 50_000;
const JOIN: Duration = Duration::from_secs(2);

/// One connection of a process. Which of its ends is this PC's is not said
/// the same way for every event, so the caller finds out by the address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Seen {
    pub pid: u32,
    pub proto: Proto,
    pub ends: [SocketAddr; 2],
}

/// Bytes, down and up together.
type Counts = Mutex<HashMap<Seen, u64>>;

/// Reads an event's data. The ports and addresses are in network order.
fn parse(id: u16, data: &[u8]) -> Option<(Seen, u64)> {
    let (proto, v6) = match id {
        10 | 11 => (Proto::Tcp, false),
        26 | 27 => (Proto::Tcp, true),
        42 | 43 => (Proto::Udp, false),
        58 | 59 => (Proto::Udp, true),
        _ => return None,
    };
    let (pid, rest) = data.split_first_chunk()?;
    let (size, rest) = rest.split_first_chunk()?;
    let (ips, rest): ([IpAddr; 2], &[u8]) = if v6 {
        let (a, rest) = rest.split_first_chunk::<16>()?;
        let (b, rest) = rest.split_first_chunk::<16>()?;
        ([Ipv6Addr::from(*a).into(), Ipv6Addr::from(*b).into()], rest)
    } else {
        let (a, rest) = rest.split_first_chunk::<4>()?;
        let (b, rest) = rest.split_first_chunk::<4>()?;
        ([Ipv4Addr::from(*a).into(), Ipv4Addr::from(*b).into()], rest)
    };
    let (a, rest) = rest.split_first_chunk()?;
    let (b, _) = rest.split_first_chunk()?;
    let ends = [SocketAddr::new(ips[0], u16::from_be_bytes(*a)), SocketAddr::new(ips[1], u16::from_be_bytes(*b))];
    let seen = Seen { pid: u32::from_le_bytes(*pid), proto, ends };
    Some((seen, u32::from_le_bytes(*size).into()))
}

unsafe extern "system" fn on_event(event: *mut EVENT_RECORD) {
    // SAFETY: Windows passes a valid event, with the context given to
    // `OpenTraceW`: counts that outlive the thread this runs on.
    let (event, counts) = unsafe {
        let event = &*event;
        (event, &*event.UserContext.cast::<Counts>())
    };
    if event.UserData.is_null() || event.EventHeader.ProviderId != KERNEL_NETWORK {
        return;
    }
    // SAFETY: the event says where its data is and how long.
    let data = unsafe { std::slice::from_raw_parts(event.UserData.cast::<u8>(), event.UserDataLength.into()) };
    let Some((seen, size)) = parse(event.EventHeader.EventDescriptor.Id, data) else { return };
    if seen.ends.iter().any(|e| e.ip().is_loopback()) {
        return;
    }
    let mut counts = counts.lock().unwrap_or_else(PoisonError::into_inner);
    if counts.len() < MAX_KEPT || counts.contains_key(&seen) {
        let n = counts.entry(seen).or_insert(0);
        *n = n.saturating_add(size);
    }
    drop(counts);
}

/// What Windows needs to start or stop a listener, with room for its name.
#[repr(C)]
struct Properties {
    head: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

impl Properties {
    fn new() -> Properties {
        let mut p = Properties { head: EVENT_TRACE_PROPERTIES::default(), name: [0; 64] };
        p.head.Wnode.BufferSize = size_of::<Properties>() as u32;
        p.head.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // Times are not used: the cheapest clock will do.
        p.head.Wnode.ClientContext = 2;
        p.head.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        p.head.BufferSize = 64; // KB
        p.head.FlushTimer = 1; // s
        p.head.LoggerNameOffset = std::mem::offset_of!(Properties, name) as u32;
        p
    }
}

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code.0 as i32)) }
}

fn stop_by_name() {
    // SAFETY: the properties have room for the name, as they say.
    let _ = unsafe { ControlTraceW(CONTROLTRACE_HANDLE::default(), NAME, &mut Properties::new().head, EVENT_TRACE_CONTROL_STOP) };
}

/// Counts from [`start`](Self::start) until it is dropped. Needs
/// administrator rights.
pub struct Meter {
    counts: Arc<Counts>,
    trace: PROCESSTRACE_HANDLE,
    thread: Option<JoinHandle<()>>,
}

impl Meter {
    pub fn start() -> io::Result<Meter> {
        let mut session = CONTROLTRACE_HANDLE::default();
        // SAFETY: as in `stop_by_name`.
        let mut start = || unsafe { StartTraceW(&mut session, NAME, &mut Properties::new().head) };
        let mut code = start();
        if code == ERROR_ALREADY_EXISTS {
            // Left by a LanControl that did not end properly.
            stop_by_name();
            code = start();
        }
        check(code)?;
        // SAFETY: the session was just started.
        let enabled = check(unsafe {
            EnableTraceEx2(
                session,
                &KERNEL_NETWORK,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                KEYWORDS,
                0,
                0,
                None,
            )
        });
        if let Err(e) = enabled {
            stop_by_name();
            return Err(e);
        }
        let counts = Arc::new(Counts::default());
        let mut log = EVENT_TRACE_LOGFILEW { LoggerName: PWSTR(NAME.0.cast_mut()), ..Default::default() };
        log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        log.Context = Arc::as_ptr(&counts).cast_mut().cast();
        // SAFETY: the name is valid and only read; the thread below keeps
        // `counts` for as long as the callback can run.
        let trace = unsafe { OpenTraceW(&mut log) };
        if trace.Value == u64::MAX {
            let e = io::Error::last_os_error();
            stop_by_name();
            return Err(e);
        }
        let kept = counts.clone();
        let thread = thread::Builder::new().name("data-meter".into()).spawn(move || {
            // Returns when the session is stopped.
            // SAFETY: opened above, and closed only after that.
            let code = unsafe { ProcessTrace(&[trace], None, None) };
            if let Err(e) = check(code) {
                log_warn!("data per app: no longer counted: {e}");
            }
            drop(kept);
        });
        let mut meter = Meter { counts, trace, thread: None };
        meter.thread = Some(thread?);
        Ok(meter)
    }

    /// What was counted since the last call.
    pub fn take(&self) -> HashMap<Seen, u64> {
        std::mem::take(&mut *self.counts.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        stop_by_name();
        // SAFETY: opened by `start`, and closed only here.
        let _ = unsafe { CloseTrace(self.trace) };
        if let Some(thread) = self.thread.take()
            && deadline::join_within(thread, JOIN).is_none()
        {
            log_warn!("data per app: the counting did not end within {} s; left running", JOIN.as_secs());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read() {
        let mut v4 = Vec::new();
        v4.extend(7u32.to_le_bytes());
        v4.extend(1400u32.to_le_bytes());
        v4.extend([1, 2, 3, 4, 10, 0, 0, 9, 0x01, 0xbb, 0xc3, 0x50]);
        v4.extend([0; 12]);
        let ends = ["1.2.3.4:443", "10.0.0.9:50000"].map(|a| a.parse().unwrap());
        assert_eq!(parse(11, &v4), Some((Seen { pid: 7, proto: Proto::Tcp, ends }, 1400)));
        assert_eq!(parse(42, &v4).unwrap().0.proto, Proto::Udp);
        assert_eq!(parse(12, &v4), None, "a connect has no data");
        assert_eq!(parse(11, &v4[..18]), None, "cut off");

        let mut v6 = v4[..8].to_vec();
        v6.extend("2001:db8::1".parse::<Ipv6Addr>().unwrap().octets());
        v6.extend("fe80::2".parse::<Ipv6Addr>().unwrap().octets());
        v6.extend([0, 53, 0, 99]);
        let ends = ["[2001:db8::1]:53", "[fe80::2]:99"].map(|a| a.parse().unwrap());
        assert_eq!(parse(59, &v6), Some((Seen { pid: 7, proto: Proto::Udp, ends }, 1400)));
        assert_eq!(parse(59, &v6[..43]), None);
    }
}
