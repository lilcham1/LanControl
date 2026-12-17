//! SOCKET-layer listener: reports which process opens which connection.
//!
//! The handle sniffs (`SNIFF | RECV_ONLY`), so it never delays or blocks a
//! connect. Each CONNECT event becomes a [`SocketEvent`] carrying the tuple
//! exactly as WinDivert reports it. So does each UDP ACCEPT (a datagram
//! from a peer this socket had not talked to): replies to such a peer raise
//! no CONNECT, and without the event their first packet would wait out the
//! router's whole hold (review M13). Accepted flows always stay Default.
//!
//! About the local address: WinDivert reports the socket's local address at
//! connect time. For a TCP connect or a connected UDP socket Windows has
//! already picked the source address and port, so it normally matches the
//! packets. If a socket was not bound to an address, the event may carry the
//! unspecified address (`0.0.0.0` / `::`) with the real local port; the
//! consumer then has to match on (protocol, local port, remote) instead of
//! the full tuple. This listener does not guess; it passes the event through.

use super::{DivertError, Handle};
use crate::{log_error, log_info, log_warn};
use crate::net::{FiveTuple, Proto};
use crossbeam_channel::Sender;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windivert_sys::address::{WINDIVERT_ADDRESS, WINDIVERT_DATA_SOCKET};
use windivert_sys::{WinDivertEvent, WinDivertFlags, WinDivertLayer};

pub const FILTER: &str = "(event == CONNECT or (event == ACCEPT and udp)) and !loopback and (tcp or udp)";

/// A program opened a connection (TCP connect, or UDP connect / first send).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketEvent {
    pub pid: u32,
    /// `local` may be the unspecified address; see the module docs.
    pub tuple: FiveTuple,
    /// When the driver saw the connect (from its timestamp), never later
    /// than the real time: the flow's first packet leaves after it.
    pub at: Instant,
    /// A peer contacted this (UDP) socket first: an ACCEPT, not a CONNECT.
    pub accepted: bool,
}

/// Opens the SOCKET-layer handle (errors are returned here) and starts the
/// listener thread. The thread ends, closing its handle, when the receiver
/// of `tx` is dropped (noticed at the next event) or the handle fails;
/// otherwise it lives until the process exits.
pub fn spawn_listener(tx: Sender<SocketEvent>) -> Result<JoinHandle<()>, DivertError> {
    let flags = WinDivertFlags::new().set_sniff().set_recv_only();
    let handle = Handle::open(FILTER, WinDivertLayer::Socket, flags, 0)?;
    thread::Builder::new()
        .name("divert-socket".into())
        .spawn(move || {
            log_info!("socket listener started");
            let mut addr = WINDIVERT_ADDRESS::default();
            loop {
                if let Err(e) = handle.recv_event(&mut addr) {
                    // New connections now wait out the router's 15 ms hold and go
                    // the default way; rules stop applying.
                    log_error!("socket listener stopped: recv failed: {e}");
                    return;
                }
                // SAFETY: SOCKET-layer address; the Socket union member is the live one.
                let data = unsafe { addr.union_field.Socket };
                let at = super::captured_at(addr.timestamp);
                note_timestamp(addr.timestamp, at);
                let accepted = matches!(addr.event(), WinDivertEvent::SocketAccept);
                if let Some(ev) = event_from(&data, addr.ipv6(), at, accepted)
                    && tx.send(ev).is_err()
                {
                    log_info!("socket listener stopped: receiver gone");
                    return;
                }
            }
        })
        .map_err(DivertError::Spawn)
}

/// Logs once if the driver's timestamps look wrong: missing (every event is
/// then handled as late, so rules stop applying), or an event that is already
/// a second old when received (that age is not engine lag). Rules failing
/// silently would otherwise only show in the `missed` counter.
fn note_timestamp(timestamp: i64, at: Instant) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static MISSING: AtomicBool = AtomicBool::new(false);
    static OLD: AtomicBool = AtomicBool::new(false);
    if timestamp <= 0 {
        if !MISSING.swap(true, Ordering::Relaxed) {
            log_error!("socket event without a driver timestamp: such connections stay on the default link");
        }
    } else if at.elapsed() >= std::time::Duration::from_secs(1) && !OLD.swap(true, Ordering::Relaxed) {
        log_warn!(
            "socket event received {} ms after its connect: clock mismatch or a stalled listener; \
             such connections stay on the default link",
            at.elapsed().as_millis()
        );
    }
}

/// Maps the SOCKET-layer address data to an event; `None` for other protocols.
pub(crate) fn event_from(d: &WINDIVERT_DATA_SOCKET, ipv6: bool, at: Instant, accepted: bool) -> Option<SocketEvent> {
    let proto = match d.protocol {
        6 => Proto::Tcp,
        17 => Proto::Udp,
        _ => return None,
    };
    let local = SocketAddr::new(socket_ip(d.local_addr, ipv6), d.local_port);
    let remote = SocketAddr::new(socket_ip(d.remote_addr, ipv6), d.remote_port);
    Some(SocketEvent { pid: d.process_id, tuple: FiveTuple { proto, local, remote }, at, accepted })
}

/// WinDivert stores addresses as four host-order 32-bit words, least
/// significant word first; IPv4 is IPv4-mapped (`::ffff:a.b.c.d`), so the
/// IPv4 value is word 0.
pub(crate) fn socket_ip(words: [u32; 4], ipv6: bool) -> IpAddr {
    if ipv6 {
        let v = words.iter().rev().fold(0u128, |acc, &w| (acc << 32) | u128::from(w));
        IpAddr::V6(Ipv6Addr::from(v))
    } else {
        IpAddr::V4(Ipv4Addr::from(words[0]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(proto: u8, local: [u32; 4], lport: u16, remote: [u32; 4], rport: u16) -> WINDIVERT_DATA_SOCKET {
        WINDIVERT_DATA_SOCKET {
            process_id: 4242,
            local_addr: local,
            remote_addr: remote,
            local_port: lport,
            remote_port: rport,
            protocol: proto,
            ..Default::default()
        }
    }

    #[test]
    fn v4_event_maps_to_tuple() {
        let d = data(6, [0xC0A8_0114, 0xFFFF, 0, 0], 50000, [0x0101_0101, 0xFFFF, 0, 0], 443);
        let ev = event_from(&d, false, Instant::now(), false).unwrap();
        assert_eq!(ev.pid, 4242);
        assert_eq!(ev.tuple.proto, Proto::Tcp);
        assert_eq!(ev.tuple.local, "192.168.1.20:50000".parse().unwrap());
        assert_eq!(ev.tuple.remote, "1.1.1.1:443".parse().unwrap());
    }

    #[test]
    fn v6_event_maps_to_tuple() {
        // 2001:db8::20 → words least significant first.
        let local = [0x0000_0020, 0, 0, 0x2001_0db8];
        let remote = [0x0000_0099, 0, 0, 0x2001_0db8];
        let ev = event_from(&data(17, local, 5000, remote, 53), true, Instant::now(), false).unwrap();
        assert_eq!(ev.tuple.proto, Proto::Udp);
        assert_eq!(ev.tuple.local, "[2001:db8::20]:5000".parse().unwrap());
        assert_eq!(ev.tuple.remote, "[2001:db8::99]:53".parse().unwrap());
    }

    #[test]
    fn unspecified_local_is_passed_through() {
        let ev = event_from(&data(17, [0, 0xFFFF, 0, 0], 6000, [0x0808_0808, 0xFFFF, 0, 0], 53), false, Instant::now(), false).unwrap();
        assert_eq!(ev.tuple.local, "0.0.0.0:6000".parse().unwrap());
    }

    #[test]
    fn accepted_udp_is_marked() {
        let d = data(17, [0xC0A8_0114, 0xFFFF, 0, 0], 27015, [0x0505_0505, 0xFFFF, 0, 0], 3478);
        assert!(event_from(&d, false, Instant::now(), true).unwrap().accepted);
        assert!(!event_from(&d, false, Instant::now(), false).unwrap().accepted);
    }

    #[test]
    fn other_protocols_are_ignored() {
        assert!(event_from(&data(1, [0; 4], 0, [0; 4], 0), false, Instant::now(), false).is_none());
    }
}
