//! IPv4/IPv6 + TCP/UDP packet parsing and in-place address rewriting.

use crate::net::{FiveTuple, Proto};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpFlags {
    pub syn: bool,
    pub fin: bool,
    pub rst: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewriteError {
    FamilyMismatch,
    Malformed,
    Unsupported,
}

const TCP: u8 = 6;
const UDP: u8 = 17;

/// A validated view of the headers of one packet.
struct Parsed {
    v6: bool,
    proto: Proto,
    /// Offset of the source address within the packet.
    src_off: usize,
    /// Offset of the destination address within the packet.
    dst_off: usize,
    /// Offset of the L4 header.
    l4: usize,
    /// End of the IP datagram (trailing link-layer padding excluded).
    end: usize,
}

impl Parsed {
    fn addr_len(&self) -> usize {
        if self.v6 { 16 } else { 4 }
    }

    fn csum_off(&self) -> usize {
        self.l4 + if self.proto == Proto::Tcp { 16 } else { 6 }
    }

    fn addr(&self, pkt: &[u8], off: usize) -> IpAddr {
        if self.v6 {
            let mut o = [0u8; 16];
            o.copy_from_slice(&pkt[off..off + 16]);
            IpAddr::V6(Ipv6Addr::from(o))
        } else {
            let mut o = [0u8; 4];
            o.copy_from_slice(&pkt[off..off + 4]);
            IpAddr::V4(Ipv4Addr::from(o))
        }
    }

    fn port(&self, pkt: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([pkt[self.l4 + off], pkt[self.l4 + off + 1]])
    }
}

fn parse(pkt: &[u8]) -> Result<Parsed, RewriteError> {
    use RewriteError::{Malformed, Unsupported};
    let first = *pkt.first().ok_or(Malformed)?;
    let (v6, proto_byte, l4, end, src_off, dst_off) = match first >> 4 {
        4 => {
            if pkt.len() < 20 {
                return Err(Malformed);
            }
            let ihl = usize::from(first & 0x0F) * 4;
            // 0 = large-send (LSO/TSO) packet: the stack leaves the length
            // for the NIC to fill in, so the buffer is the datagram.
            let total = match usize::from(u16::from_be_bytes([pkt[2], pkt[3]])) {
                0 => pkt.len(),
                n => n,
            };
            if ihl < 20 || total < ihl || total > pkt.len() {
                return Err(Malformed);
            }
            let frag = u16::from_be_bytes([pkt[6], pkt[7]]);
            if frag & 0x3FFF != 0 {
                // MF set or non-zero offset
                return Err(Unsupported);
            }
            (false, pkt[9], ihl, total, 12, 16)
        }
        6 => {
            if pkt.len() < 40 {
                return Err(Malformed);
            }
            // 0 = large-send packet (as for IPv4); a jumbogram would also
            // say 0, but it needs a hop-by-hop header, which is unsupported.
            let payload = match usize::from(u16::from_be_bytes([pkt[4], pkt[5]])) {
                0 => pkt.len() - 40,
                n => n,
            };
            if 40 + payload > pkt.len() {
                return Err(Malformed);
            }
            (true, pkt[6], 40, 40 + payload, 8, 24)
        }
        _ => return Err(Malformed),
    };
    let (proto, min) = match proto_byte {
        TCP => (Proto::Tcp, 20),
        UDP => (Proto::Udp, 8),
        _ => return Err(Unsupported),
    };
    if end < l4 + min {
        return Err(Malformed);
    }
    Ok(Parsed { v6, proto, src_off, dst_off, l4, end })
}

fn tuple(pkt: &[u8], outbound: bool) -> Option<FiveTuple> {
    let p = parse(pkt).ok()?;
    let src = SocketAddr::new(p.addr(pkt, p.src_off), p.port(pkt, 0));
    let dst = SocketAddr::new(p.addr(pkt, p.dst_off), p.port(pkt, 2));
    let (local, remote) = if outbound { (src, dst) } else { (dst, src) };
    Some(FiveTuple { proto: p.proto, local, remote })
}

/// Where a UDP packet's payload is in `pkt`.
pub fn udp_payload(pkt: &[u8]) -> Option<std::ops::Range<usize>> {
    let p = parse(pkt).ok()?;
    let start = p.l4 + 8;
    (p.proto == Proto::Udp && start <= p.end).then_some(start..p.end)
}

/// Makes a UDP packet's payload `payload` bytes long, which must not be more
/// than it was. Returns the packet's new length; the checksums are not updated.
pub fn shorten_udp(pkt: &mut [u8], payload: usize) -> usize {
    let Ok(p) = parse(pkt) else { return pkt.len() };
    let udp = 8 + payload;
    let end = p.l4 + udp;
    pkt[p.l4 + 4..p.l4 + 6].copy_from_slice(&(udp as u16).to_be_bytes());
    let (at, len) = if p.v6 { (4, udp) } else { (2, end) };
    pkt[at..at + 2].copy_from_slice(&(len as u16).to_be_bytes());
    end
}

/// Tuple of an outgoing packet: local = source, remote = destination.
pub fn outbound_tuple(pkt: &[u8]) -> Option<FiveTuple> {
    tuple(pkt, true)
}

/// Tuple of an incoming packet: local = destination, remote = source.
pub fn inbound_tuple(pkt: &[u8]) -> Option<FiveTuple> {
    tuple(pkt, false)
}

fn rewrite(pkt: &mut [u8], new: IpAddr, source: bool) -> Result<(), RewriteError> {
    let p = parse(pkt)?;
    if p.v6 != new.is_ipv6() {
        return Err(RewriteError::FamilyMismatch);
    }
    let off = if source { p.src_off } else { p.dst_off };
    let n = p.addr_len();
    // On the stack: this runs for every packet of a redirected flow (#7).
    let mut new_buf = [0u8; 16];
    match new {
        IpAddr::V4(a) => new_buf[..4].copy_from_slice(&a.octets()),
        IpAddr::V6(a) => new_buf.copy_from_slice(&a.octets()),
    }
    let new_bytes = &new_buf[..n];
    let mut old_buf = [0u8; 16];
    old_buf[..n].copy_from_slice(&pkt[off..off + n]);
    let old_bytes = &old_buf[..n];
    let csum_off = p.csum_off();
    let udp = p.proto == Proto::Udp;
    let l4_csum = u16::from_be_bytes([pkt[csum_off], pkt[csum_off + 1]]);

    pkt[off..off + n].copy_from_slice(new_bytes);

    if !p.v6 {
        let c = u16::from_be_bytes([pkt[10], pkt[11]]);
        let c = update_checksum(c, old_bytes, new_bytes);
        pkt[10..12].copy_from_slice(&c.to_be_bytes());
    }
    // UDP over IPv4 with checksum 0 means "none"; keep it that way.
    if !(udp && !p.v6 && l4_csum == 0) {
        let mut c = update_checksum(l4_csum, old_bytes, new_bytes);
        if udp && c == 0 {
            c = 0xFFFF;
        }
        pkt[csum_off..csum_off + 2].copy_from_slice(&c.to_be_bytes());
    }
    Ok(())
}

/// RFC 1624 eqn. 3: HC' = ~(~HC + ~m + m'), applied per 16-bit word.
fn update_checksum(mut hc: u16, old: &[u8], new: &[u8]) -> u16 {
    for (o, n) in old.as_chunks::<2>().0.iter().zip(new.as_chunks::<2>().0) {
        let m = u32::from(u16::from_be_bytes(*o));
        let m2 = u32::from(u16::from_be_bytes(*n));
        let mut sum = u32::from(!hc) + u32::from(!(m as u16)) + m2;
        while sum > 0xFFFF {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        hc = !(sum as u16);
    }
    hc
}

/// Replace the source address, fixing IP and TCP/UDP checksums incrementally.
/// On error the packet is left unchanged.
pub fn rewrite_source(pkt: &mut [u8], new: IpAddr) -> Result<(), RewriteError> {
    rewrite(pkt, new, true)
}

/// Replace the destination address, fixing checksums incrementally.
/// On error the packet is left unchanged.
pub fn rewrite_destination(pkt: &mut [u8], new: IpAddr) -> Result<(), RewriteError> {
    rewrite(pkt, new, false)
}

/// Replaces the port next to the address that [`rewrite_source`] (`source`)
/// or [`rewrite_destination`] replaces, fixing the checksum incrementally.
pub fn rewrite_port(pkt: &mut [u8], new: u16, source: bool) -> Result<(), RewriteError> {
    let p = parse(pkt)?;
    let (at, csum) = (p.l4 + if source { 0 } else { 2 }, p.csum_off());
    let old = [pkt[at], pkt[at + 1]];
    pkt[at..at + 2].copy_from_slice(&new.to_be_bytes());
    let c = u16::from_be_bytes([pkt[csum], pkt[csum + 1]]);
    let udp = p.proto == Proto::Udp;
    if !(udp && !p.v6 && c == 0) {
        let c = match update_checksum(c, &old, &new.to_be_bytes()) {
            0 if udp => 0xFFFF,
            c => c,
        };
        pkt[csum..csum + 2].copy_from_slice(&c.to_be_bytes());
    }
    Ok(())
}

/// Lowers the MSS option of a TCP SYN or SYN-ACK to `max`, fixing the TCP
/// checksum. Returns whether it changed anything. A connection moved to
/// another link was set up for the first link's packet size; this keeps both
/// ends' segments small enough for the other (a phone's network is often
/// smaller, and its "too big" messages never reach the moved connection).
pub fn clamp_mss(pkt: &mut [u8], max: u16) -> bool {
    let Ok(p) = parse(pkt) else { return false };
    if p.proto != Proto::Tcp || pkt[p.l4 + 13] & 0x02 == 0 {
        return false;
    }
    let header = usize::from(pkt[p.l4 + 12] >> 4) * 4;
    if header < 20 || p.l4 + header > p.end {
        return false;
    }
    let (mut i, end) = (p.l4 + 20, p.l4 + header);
    while i < end {
        match pkt[i] {
            0 => break,
            1 => i += 1,
            kind => {
                let Some(&len) = pkt.get(i + 1).filter(|_| i + 1 < end) else { break };
                let len = usize::from(len);
                if len < 2 || i + len > end {
                    break;
                }
                if kind == 2 && len == 4 {
                    let old = [pkt[i + 2], pkt[i + 3]];
                    if u16::from_be_bytes(old) <= max {
                        return false;
                    }
                    let new = max.to_be_bytes();
                    pkt[i + 2..i + 4].copy_from_slice(&new);
                    let c = p.csum_off();
                    // The sum is of 16-bit words: swap both if the value is
                    // not on a word boundary.
                    let (o, n) = if (i + 2 - p.l4) % 2 == 0 { (old, new) } else { ([old[1], old[0]], [new[1], new[0]]) };
                    let sum = update_checksum(u16::from_be_bytes([pkt[c], pkt[c + 1]]), &o, &n);
                    pkt[c..c + 2].copy_from_slice(&sum.to_be_bytes());
                    return true;
                }
                i += len;
            }
        }
    }
    false
}

/// SYN/FIN/RST flags of a TCP packet; `None` for UDP or unparseable packets.
pub fn tcp_flags(pkt: &[u8]) -> Option<TcpFlags> {
    let p = parse(pkt).ok()?;
    if p.proto != Proto::Tcp {
        return None;
    }
    let f = pkt[p.l4 + 13];
    Some(TcpFlags { fin: f & 0x01 != 0, syn: f & 0x02 != 0, rst: f & 0x04 != 0 })
}

/// True for a TCP segment with SYN set and ACK clear (a connection attempt,
/// not a SYN-ACK). False for UDP or unparseable packets.
pub fn is_tcp_syn(pkt: &[u8]) -> bool {
    let Ok(p) = parse(pkt) else { return false };
    p.proto == Proto::Tcp && pkt[p.l4 + 13] & 0x12 == 0x02
}

fn sum_words(data: &[u8], mut sum: u32) -> u32 {
    let (words, rest) = data.as_chunks::<2>();
    for w in words {
        sum += u32::from(u16::from_be_bytes(*w));
    }
    if let [last] = rest {
        sum += u32::from(*last) << 8;
    }
    sum
}

fn fold(mut sum: u32) -> u16 {
    while sum > 0xFFFF {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum as u16
}

/// Full recompute of the IPv4 header checksum and the TCP/UDP checksum.
///
/// The pseudo-header's upper-layer length is taken from the IP header (the
/// segment up to the datagram's end), not from the UDP length field, and
/// trailing link-layer padding is left out. For a large-send packet (IP
/// length 0) that is the whole buffer, whose L4 checksum the NIC fills in,
/// so such a packet is not expected to pass. Test helper and diagnostics only.
pub fn checksums_valid(pkt: &[u8]) -> bool {
    let Ok(p) = parse(pkt) else { return false };
    if !p.v6 && fold(sum_words(&pkt[..p.l4], 0)) != 0xFFFF {
        return false;
    }
    let seg = &pkt[p.l4..p.end];
    let csum = u16::from_be_bytes([pkt[p.csum_off()], pkt[p.csum_off() + 1]]);
    if p.proto == Proto::Udp && !p.v6 && csum == 0 {
        return true;
    }
    let n = p.addr_len();
    let mut sum = sum_words(&pkt[p.src_off..p.src_off + n], 0);
    sum = sum_words(&pkt[p.dst_off..p.dst_off + n], sum);
    sum += if p.proto == Proto::Tcp { u32::from(TCP) } else { u32::from(UDP) };
    sum += seg.len() as u32; // upper-layer length fits in 16 bits here
    sum = sum_words(seg, sum);
    fold(sum) == 0xFFFF
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// A SYN with these TCP options.
    fn syn_with(options: &[u8]) -> Vec<u8> {
        let syn = TcpFlags { syn: true, ..TcpFlags::default() };
        build_v4_tcp_options("192.168.1.20", "1.1.1.1", 50000, 443, syn, options)
    }

    #[test]
    fn the_mss_of_a_syn_is_lowered_and_the_checksum_kept() {
        let mss = |p: &[u8], at: usize| u16::from_be_bytes([p[at], p[at + 1]]);
        let mut p = syn_with(&[2, 4, 0x05, 0xB4]); // 1460
        assert!(checksums_valid(&p));
        assert!(clamp_mss(&mut p, 1360));
        assert_eq!(mss(&p, 42), 1360);
        assert!(checksums_valid(&p));
        assert!(!clamp_mss(&mut p, 1400), "never raised");
        // After a no-op and window scale, at an odd place.
        let mut odd = syn_with(&[1, 3, 3, 8, 2, 4, 0x05, 0xB4, 0, 0, 0, 0]);
        assert!(checksums_valid(&odd));
        assert!(clamp_mss(&mut odd, 1360));
        assert_eq!(mss(&odd, 46), 1360);
        assert!(checksums_valid(&odd));
        // Not a SYN, or no option: unchanged.
        let mut data = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, &[2, 4, 0x05, 0xB4]);
        assert!(!clamp_mss(&mut data, 1360));
        let mut bare = syn_with(&[]);
        assert!(!clamp_mss(&mut bare, 1360));
        // A broken option list is left alone.
        let mut broken = syn_with(&[2, 9, 0x05, 0xB4]);
        assert!(!clamp_mss(&mut broken, 1360));
    }

    #[test]
    fn v4_tcp_rewrite_source_keeps_checksums_valid() {
        let mut p = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        assert!(checksums_valid(&p));
        rewrite_source(&mut p, "172.20.10.2".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("172.20.10.2:50000"));
    }

    #[test]
    fn v4_tcp_rewrite_destination_keeps_checksums_valid() {
        let mut p = build_v4_tcp("1.1.1.1", "172.20.10.2", 443, 50000, b"odd");
        rewrite_destination(&mut p, "192.168.1.20".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        let t = inbound_tuple(&p).unwrap();
        assert_eq!(t.local, sa("192.168.1.20:50000"));
        assert_eq!(t.remote, sa("1.1.1.1:443"));
        assert_eq!(t.proto, Proto::Tcp);
    }

    #[test]
    fn v4_udp_rewrite_keeps_checksums_valid() {
        let mut p = build_v4_udp("192.168.1.20", "8.8.8.8", 5353, 53, b"query");
        rewrite_source(&mut p, "10.0.0.7".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        let t = outbound_tuple(&p).unwrap();
        assert_eq!(t.proto, Proto::Udp);
        assert_eq!(t.remote, sa("8.8.8.8:53"));
    }

    #[test]
    fn a_new_port_keeps_checksums_valid() {
        for mut p in [
            build_v4_udp("192.168.1.20", "8.8.8.8", 5353, 53, b"query"),
            build_v6_udp("2001:db8::1", "2001:db8::2", 5353, 53, b"abc"),
            build_v4_udp_no_checksum("192.168.1.20", "8.8.8.8", 5353, 53, b"x"),
        ] {
            rewrite_port(&mut p, 47001, true).unwrap();
            rewrite_port(&mut p, 40001, false).unwrap();
            assert!(checksums_valid(&p));
            let t = outbound_tuple(&p).unwrap();
            assert_eq!((t.local.port(), t.remote.port()), (47001, 40001));
        }
    }

    #[test]
    fn v6_udp_rewrite_destination_keeps_checksums_valid() {
        let mut p = build_v6_udp("2001:db8::1", "2001:db8::2", 40000, 53, b"abc");
        assert!(checksums_valid(&p));
        rewrite_destination(&mut p, "2001:db8:1::99".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        assert_eq!(outbound_tuple(&p).unwrap().remote, sa("[2001:db8:1::99]:53"));
        assert_eq!(inbound_tuple(&p).unwrap().local, sa("[2001:db8:1::99]:53"));
    }

    #[test]
    fn v6_tcp_rewrite_source_keeps_checksums_valid() {
        let mut p = build_v6_tcp("2001:db8::1", "2001:db8::2", 40000, 443, b"hello!!");
        rewrite_source(&mut p, "fe80::abcd".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("[fe80::abcd]:40000"));
    }

    #[test]
    fn v4_udp_zero_checksum_stays_zero() {
        let mut p = build_v4_udp_no_checksum("192.168.1.20", "8.8.8.8", 5353, 53, b"q");
        assert_eq!(&p[26..28], &[0, 0]);
        rewrite_source(&mut p, "10.0.0.7".parse().unwrap()).unwrap();
        assert_eq!(&p[26..28], &[0, 0]);
        assert!(checksums_valid(&p));
    }

    #[test]
    fn family_mismatch_is_error() {
        let mut p = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        let before = p.clone();
        assert_eq!(
            rewrite_source(&mut p, "2001:db8::1".parse().unwrap()),
            Err(RewriteError::FamilyMismatch)
        );
        assert_eq!(
            rewrite_destination(&mut p, "2001:db8::1".parse().unwrap()),
            Err(RewriteError::FamilyMismatch)
        );
        assert_eq!(p, before);
        let mut p6 = build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"x");
        let before6 = p6.clone();
        assert_eq!(
            rewrite_source(&mut p6, "10.0.0.1".parse().unwrap()),
            Err(RewriteError::FamilyMismatch)
        );
        assert_eq!(p6, before6);
    }

    #[test]
    fn truncated_packet_is_malformed() {
        let full = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hi");
        let mut p = full[..10].to_vec();
        assert!(outbound_tuple(&p).is_none());
        assert!(inbound_tuple(&p).is_none());
        assert!(tcp_flags(&p).is_none());
        assert!(!checksums_valid(&p));
        assert_eq!(rewrite_source(&mut p, "10.0.0.1".parse().unwrap()), Err(RewriteError::Malformed));
        // IP header intact but TCP header cut short.
        let mut q = full[..30].to_vec();
        assert!(outbound_tuple(&q).is_none());
        let before = q.clone();
        assert_eq!(rewrite_source(&mut q, "10.0.0.1".parse().unwrap()), Err(RewriteError::Malformed));
        assert_eq!(q, before);
        assert_eq!(rewrite_source(&mut [], "10.0.0.1".parse().unwrap()), Err(RewriteError::Malformed));
    }

    #[test]
    fn tcp_flags_read() {
        let syn = build_v4_tcp_flags("1.2.3.4", "5.6.7.8", 1, 2, TcpFlags { syn: true, ..Default::default() }, b"");
        assert_eq!(tcp_flags(&syn), Some(TcpFlags { syn: true, fin: false, rst: false }));
        let rst = build_v6_tcp_flags("2001:db8::1", "2001:db8::2", 1, 2, TcpFlags { rst: true, ..Default::default() }, b"");
        assert_eq!(tcp_flags(&rst), Some(TcpFlags { syn: false, fin: false, rst: true }));
        let fin = build_v4_tcp_flags("1.2.3.4", "5.6.7.8", 1, 2, TcpFlags { fin: true, ..Default::default() }, b"");
        assert_eq!(tcp_flags(&fin), Some(TcpFlags { syn: false, fin: true, rst: false }));
        let udp = build_v4_udp("1.2.3.4", "5.6.7.8", 1, 2, b"x");
        assert_eq!(tcp_flags(&udp), None);
    }

    #[test]
    fn v4_options_are_handled() {
        let base = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"hey");
        // Insert 4 option bytes (NOPs) after the 20-byte header; IHL = 6.
        let mut p = base[..20].to_vec();
        p.extend_from_slice(&[1, 1, 1, 1]);
        p.extend_from_slice(&base[20..]);
        p[0] = 0x46;
        let total = (p.len() as u16).to_be_bytes();
        p[2..4].copy_from_slice(&total);
        // Recompute IP header checksum and TCP checksum independently.
        p[10..12].copy_from_slice(&[0, 0]);
        let mut sum = 0u32;
        for c in p[..24].chunks(2) {
            sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
        }
        while sum > 0xFFFF {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        p[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        // TCP checksum is unchanged from the base packet (same segment and pseudo header).
        assert!(checksums_valid(&p));
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("192.168.1.20:50000"));
        rewrite_source(&mut p, "172.20.10.2".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("172.20.10.2:50000"));
    }

    #[test]
    fn v4_fragments_unsupported() {
        for flags_off in [[0x20u8, 0x00], [0x00, 0x08]] {
            let mut p = build_v4_udp("1.2.3.4", "5.6.7.8", 1, 2, b"xyz");
            p[6..8].copy_from_slice(&flags_off);
            let before = p.clone();
            assert!(outbound_tuple(&p).is_none());
            assert!(inbound_tuple(&p).is_none());
            assert_eq!(rewrite_source(&mut p, "10.0.0.1".parse().unwrap()), Err(RewriteError::Unsupported));
            assert_eq!(p, before);
        }
    }

    #[test]
    fn v6_extension_header_unsupported() {
        let mut p = build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"xyz");
        p[6] = 0; // hop-by-hop options
        let before = p.clone();
        assert!(outbound_tuple(&p).is_none());
        assert_eq!(rewrite_source(&mut p, "2001:db8::9".parse().unwrap()), Err(RewriteError::Unsupported));
        assert_eq!(p, before);
    }

    #[test]
    fn other_protocols_unsupported() {
        let mut p = build_v4_udp("1.2.3.4", "5.6.7.8", 1, 2, b"xyz");
        p[9] = 1; // ICMP
        assert!(outbound_tuple(&p).is_none());
        assert_eq!(rewrite_source(&mut p, "10.0.0.1".parse().unwrap()), Err(RewriteError::Unsupported));
    }

    #[test]
    fn udp_checksum_that_comes_out_zero_is_sent_as_ffff() {
        // Review #6: 0 means "no checksum" in UDP, so a computed 0 is 0xFFFF.
        for v6 in [false, true] {
            let base = if v6 {
                build_v6_udp("2001:db8::20", "2001:db8::1", 5000, 53, b"q")
            } else {
                build_v4_udp("192.168.1.20", "8.8.8.8", 5000, 53, b"q")
            };
            let csum_off = if v6 { 40 + 6 } else { 20 + 6 };
            let hit = (0..=u16::MAX).find_map(|i| {
                let mut p = base.clone();
                let [a, b] = i.to_be_bytes();
                let new: IpAddr = if v6 {
                    IpAddr::V6(Ipv6Addr::new(0x2a00, 1, 0, 0, 0, 0, 0, u16::from_be_bytes([a, b])))
                } else {
                    IpAddr::V4(Ipv4Addr::new(172, 20, a, b))
                };
                rewrite_source(&mut p, new).unwrap();
                (p[csum_off..csum_off + 2] == [0xFF, 0xFF]).then_some(p)
            });
            let p = hit.expect("some source address makes the checksum come out 0");
            assert!(checksums_valid(&p), "0xFFFF is a valid UDP checksum (v6={v6})");
        }
    }

    #[test]
    fn ipv4_link_padding_is_ignored_and_left_alone() {
        // Review #6: a short frame padded past the IP total length.
        let mut p = build_v4_udp("192.168.1.20", "8.8.8.8", 5000, 53, b"q");
        let len = p.len();
        p.extend_from_slice(&[0xAA; 6]);
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("192.168.1.20:5000"));
        rewrite_source(&mut p, "172.20.10.2".parse().unwrap()).unwrap();
        assert!(checksums_valid(&p));
        assert_eq!(&p[len..], &[0xAA; 6], "padding untouched");
        assert_eq!(outbound_tuple(&p).unwrap().local, sa("172.20.10.2:5000"));
    }

    #[test]
    fn checksums_valid_detects_corruption() {
        let mut p = build_v4_tcp("1.2.3.4", "5.6.7.8", 1, 2, b"data");
        assert!(checksums_valid(&p));
        let n = p.len();
        p[n - 1] ^= 0xFF;
        assert!(!checksums_valid(&p));
        let mut q = build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"data");
        q[10] ^= 0x01;
        assert!(!checksums_valid(&q));
    }

    /// A large-send (LSO/TSO) packet: the IP length field is 0 and the
    /// buffer is the whole datagram.
    fn zero_ip_length(mut p: Vec<u8>) -> Vec<u8> {
        if p[0] >> 4 == 4 {
            p[2..4].copy_from_slice(&[0, 0]);
            // Keep the IPv4 header checksum right for the zeroed field.
            p[10..12].copy_from_slice(&[0, 0]);
            let c = !fold(sum_words(&p[..20], 0));
            p[10..12].copy_from_slice(&c.to_be_bytes());
        } else {
            p[4..6].copy_from_slice(&[0, 0]);
        }
        p
    }

    #[test]
    fn lso_v4_zero_total_length_uses_buffer_length() {
        let p = zero_ip_length(build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, &vec![0xAB; 3000]));
        let t = outbound_tuple(&p).expect("LSO packet parses");
        assert_eq!(t.local, sa("192.168.1.20:50000"));
        assert_eq!(t.remote, sa("1.1.1.1:443"));
        assert_eq!(tcp_flags(&p).map(|f| f.syn), Some(false));
        let mut q = p.clone();
        rewrite_source(&mut q, "172.20.10.2".parse().unwrap()).unwrap();
        assert_eq!(outbound_tuple(&q).unwrap().local, sa("172.20.10.2:50000"));
        // Length field stays 0 (the NIC fills it); only the address changed.
        assert_eq!(&q[2..4], &[0, 0]);
        assert_eq!(&q[20..36], &p[20..36]);
        assert_eq!(&q[38..], &p[38..]);
        // The incremental update keeps the IPv4 header checksum right.
        assert_eq!(fold(sum_words(&q[..20], 0)), 0xFFFF);
    }

    #[test]
    fn lso_v6_zero_payload_length_uses_buffer_length() {
        let p = zero_ip_length(build_v6_tcp("2001:db8::1", "2001:db8::2", 40000, 443, &vec![0xCD; 5000]));
        let t = outbound_tuple(&p).expect("LSO packet parses");
        assert_eq!(t.local, sa("[2001:db8::1]:40000"));
        let mut q = p.clone();
        rewrite_source(&mut q, "2001:db8:aa::2".parse().unwrap()).unwrap();
        assert_eq!(outbound_tuple(&q).unwrap().local, sa("[2001:db8:aa::2]:40000"));
        assert_eq!(&q[4..6], &[0, 0]);
        // Inbound direction too (a coalesced receive could look the same).
        let mut r = zero_ip_length(build_v6_udp("2001:db8::2", "2001:db8:aa::2", 53, 40000, b"answer"));
        rewrite_destination(&mut r, "2001:db8::1".parse().unwrap()).unwrap();
        assert_eq!(inbound_tuple(&r).unwrap().local, sa("[2001:db8::1]:40000"));
    }

    #[test]
    fn zero_length_header_only_is_still_malformed() {
        // Length 0 and no room for a transport header: nothing to parse.
        let full = build_v4_tcp("192.168.1.20", "1.1.1.1", 50000, 443, b"");
        let p = zero_ip_length(full[..30].to_vec());
        assert!(outbound_tuple(&p).is_none());
        let v6 = zero_ip_length(build_v6_udp("2001:db8::1", "2001:db8::2", 1, 2, b"")[..44].to_vec());
        assert!(outbound_tuple(&v6).is_none());
    }

    #[test]
    fn rewrite_many_addresses_and_payload_lengths() {
        // Exercise carry and odd-length edge cases.
        let addrs = ["0.0.0.0", "255.255.255.255", "255.255.0.1", "1.0.255.255", "10.200.30.4"];
        for payload_len in 0..9usize {
            let payload = vec![0xFFu8; payload_len];
            for a in addrs {
                for b in addrs {
                    let mut t = build_v4_tcp(a, "9.9.9.9", 65535, 65535, &payload);
                    rewrite_source(&mut t, b.parse().unwrap()).unwrap();
                    assert!(checksums_valid(&t), "tcp {a}->{b} len {payload_len}");
                    let mut u = build_v4_udp("9.9.9.9", a, 65535, 65535, &payload);
                    rewrite_destination(&mut u, b.parse().unwrap()).unwrap();
                    assert!(checksums_valid(&u), "udp {a}->{b} len {payload_len}");
                }
            }
        }
    }
}
