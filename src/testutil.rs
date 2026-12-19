//! Test-only packet builders. Checksums are computed here by a plain full
//! recompute, independent of the incremental code in `packet`.

use crate::packet::TcpFlags;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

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

fn l4_checksum(src: IpAddr, dst: IpAddr, proto: u8, segment: &[u8]) -> u16 {
    let mut sum = 0u32;
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            sum = sum_words(&s.octets(), sum);
            sum = sum_words(&d.octets(), sum);
            sum += u32::from(proto);
            sum += segment.len() as u32;
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            sum = sum_words(&s.octets(), sum);
            sum = sum_words(&d.octets(), sum);
            let len = segment.len() as u32;
            sum += (len >> 16) + (len & 0xFFFF);
            sum += u32::from(proto);
        }
        _ => unreachable!("mixed address families"),
    }
    sum = sum_words(segment, sum);
    !fold(sum)
}

fn tcp_segment(sport: u16, dport: u16, flags: TcpFlags, payload: &[u8]) -> Vec<u8> {
    let mut s = Vec::with_capacity(20 + payload.len());
    s.extend_from_slice(&sport.to_be_bytes());
    s.extend_from_slice(&dport.to_be_bytes());
    s.extend_from_slice(&1u32.to_be_bytes()); // seq
    s.extend_from_slice(&0u32.to_be_bytes()); // ack
    s.push(5 << 4); // data offset
    let mut f = 0x10u8; // ACK
    if flags.fin {
        f |= 0x01;
    }
    if flags.syn {
        f |= 0x02;
    }
    if flags.rst {
        f |= 0x04;
    }
    s.push(f);
    s.extend_from_slice(&65535u16.to_be_bytes()); // window
    s.extend_from_slice(&[0, 0, 0, 0]); // checksum, urgent
    s.extend_from_slice(payload);
    s
}

fn udp_segment(sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let mut s = Vec::with_capacity(8 + payload.len());
    s.extend_from_slice(&sport.to_be_bytes());
    s.extend_from_slice(&dport.to_be_bytes());
    s.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
    s.extend_from_slice(&[0, 0]);
    s.extend_from_slice(payload);
    s
}

fn finish_segment(seg: &mut [u8], csum_off: usize, src: IpAddr, dst: IpAddr, proto: u8, udp: bool) {
    let mut c = l4_checksum(src, dst, proto, seg);
    if udp && c == 0 {
        c = 0xFFFF;
    }
    seg[csum_off..csum_off + 2].copy_from_slice(&c.to_be_bytes());
}

fn v4_packet(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, seg: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(20 + seg.len());
    p.push(0x45);
    p.push(0);
    p.extend_from_slice(&((20 + seg.len()) as u16).to_be_bytes());
    p.extend_from_slice(&[0x12, 0x34]); // id
    p.extend_from_slice(&[0x40, 0x00]); // DF, no fragment
    p.push(64);
    p.push(proto);
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    let c = !fold(sum_words(&p[..20], 0));
    p[10..12].copy_from_slice(&c.to_be_bytes());
    p.extend_from_slice(seg);
    p
}

fn v6_packet(src: Ipv6Addr, dst: Ipv6Addr, next: u8, seg: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(40 + seg.len());
    p.extend_from_slice(&[0x60, 0, 0, 0]);
    p.extend_from_slice(&(seg.len() as u16).to_be_bytes());
    p.push(next);
    p.push(64);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    p.extend_from_slice(seg);
    p
}

fn v4(s: &str) -> Ipv4Addr {
    s.parse().expect("bad IPv4 literal")
}

fn v6(s: &str) -> Ipv6Addr {
    s.parse().expect("bad IPv6 literal")
}

pub fn build_v4_tcp_flags(
    src: &str,
    dst: &str,
    sport: u16,
    dport: u16,
    flags: TcpFlags,
    payload: &[u8],
) -> Vec<u8> {
    let (s, d) = (v4(src), v4(dst));
    let mut seg = tcp_segment(sport, dport, flags, payload);
    finish_segment(&mut seg, 16, IpAddr::V4(s), IpAddr::V4(d), 6, false);
    v4_packet(s, d, 6, &seg)
}

/// IPv4 TCP whose header carries `options` (a multiple of 4 bytes).
pub fn build_v4_tcp_options(src: &str, dst: &str, sport: u16, dport: u16, flags: TcpFlags, options: &[u8]) -> Vec<u8> {
    let (s, d) = (v4(src), v4(dst));
    let mut seg = tcp_segment(sport, dport, flags, options);
    seg[12] = (((20 + options.len()) / 4) as u8) << 4;
    finish_segment(&mut seg, 16, IpAddr::V4(s), IpAddr::V4(d), 6, false);
    v4_packet(s, d, 6, &seg)
}

pub fn build_v4_tcp(src: &str, dst: &str, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    build_v4_tcp_flags(src, dst, sport, dport, TcpFlags::default(), payload)
}

pub fn build_v4_udp(src: &str, dst: &str, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let (s, d) = (v4(src), v4(dst));
    let mut seg = udp_segment(sport, dport, payload);
    finish_segment(&mut seg, 6, IpAddr::V4(s), IpAddr::V4(d), 17, true);
    v4_packet(s, d, 17, &seg)
}

/// IPv4 UDP with the checksum field left at 0 ("no checksum").
pub fn build_v4_udp_no_checksum(src: &str, dst: &str, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let seg = udp_segment(sport, dport, payload);
    v4_packet(v4(src), v4(dst), 17, &seg)
}

pub fn build_v6_tcp_flags(
    src: &str,
    dst: &str,
    sport: u16,
    dport: u16,
    flags: TcpFlags,
    payload: &[u8],
) -> Vec<u8> {
    let (s, d) = (v6(src), v6(dst));
    let mut seg = tcp_segment(sport, dport, flags, payload);
    finish_segment(&mut seg, 16, IpAddr::V6(s), IpAddr::V6(d), 6, false);
    v6_packet(s, d, 6, &seg)
}

pub fn build_v6_tcp(src: &str, dst: &str, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    build_v6_tcp_flags(src, dst, sport, dport, TcpFlags::default(), payload)
}

pub fn build_v6_udp(src: &str, dst: &str, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let (s, d) = (v6(src), v6(dst));
    let mut seg = udp_segment(sport, dport, payload);
    finish_segment(&mut seg, 6, IpAddr::V6(s), IpAddr::V6(d), 17, true);
    v6_packet(s, d, 17, &seg)
}
