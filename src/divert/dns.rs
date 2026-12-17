//! Keeps Steam off a download server that only one connection can reach.
//!
//! Steam looks up `lancache.steamcontent.com`. If the answer is a private
//! address, it downloads everything from there, whatever server it was told
//! to use. Some internet providers answer with a server inside their own
//! network, which a phone or another provider cannot reach: a rule that sends
//! Steam there then gets no download at all. So while Steam has such a rule,
//! that answer is changed to "no such name", which is what Steam gets from
//! most providers. It then uses its public servers.
//!
//! Only answers to plain DNS (UDP port 53) can be changed.

use crate::config::{Config, Target};
use crate::links::{Link, LinkId};
use crate::packet;
use std::net::{IpAddr, Ipv4Addr};

/// `lancache.steamcontent.com` as it is in a DNS message.
const NAME: &[u8] = b"\x08lancache\x0csteamcontent\x03com\x00";
const HEADER: usize = 12;

/// The filter term for answers about a name that starts with `lancache.s`.
pub const FILTER: &str = "udp.SrcPort == 53 and udp.PayloadLength > 40 and udp.Payload32[3] == 0x086c616e and \
                          udp.Payload32[4] == 0x63616368 and udp.Payload32[5] == 0x650c7374";

/// Whether a rule may send Steam out another connection than the default.
pub fn steam_leaves_default(config: &Config, links: &[Link]) -> bool {
    let other = |id: &LinkId| links.iter().any(|l| l.id == *id && l.usable() && !l.is_default);
    config.rules.iter().filter(|r| !r.paused).any(|r| {
        let steam = r.program.file_name().is_some_and(|n| n.eq_ignore_ascii_case("steam.exe"));
        steam
            && match &r.target {
                Target::Link(id) => other(id),
                Target::Combined { links, .. } => links.iter().any(other),
            }
    })
}

/// If `pkt` says that Steam's cache is a server in the provider's network,
/// makes it say that there is none. Returns the packet's new length; its
/// checksums are then to be calculated again. A cache at home, in the network
/// of one of `links`, stays: every connection's programs reach it directly.
pub fn hide_provider_cache(pkt: &mut [u8], links: &[Link]) -> Option<usize> {
    let body = packet::udp_payload(pkt)?;
    let dns = pkt.get(body.clone())?;
    let question_end = HEADER + NAME.len() + 4;
    let count = |at: usize| u16::from_be_bytes([dns[at], dns[at + 1]]);
    let about_it = dns.len() > question_end
        && dns[2] & 0x80 != 0
        && count(4) == 1
        && dns[HEADER..HEADER + NAME.len()].eq_ignore_ascii_case(NAME);
    if !about_it {
        return None;
    }
    let found = addresses(dns, question_end, count(6));
    let at_home = |a: &Ipv4Addr| links.iter().any(|l| l.on_link(IpAddr::V4(*a)));
    if !found.iter().any(is_provider_own) || found.iter().any(at_home) {
        return None;
    }
    let dns = &mut pkt[body.start..body.start + question_end];
    dns[3] = dns[3] & 0xF0 | 3; // no such name
    dns[6..HEADER].fill(0); // no answers
    Some(packet::shorten_udp(pkt, question_end))
}

/// Private, or behind a provider's shared address (100.64.0.0/10).
fn is_provider_own(a: &Ipv4Addr) -> bool {
    let [first, second, ..] = a.octets();
    a.is_private() || (first == 100 && second & 0xC0 == 64)
}

/// The IPv4 addresses in the `count` answers that begin at `at`.
fn addresses(dns: &[u8], mut at: usize, count: u16) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    for _ in 0..count {
        let Some(after_name) = skip_name(dns, at) else { break };
        let Some(&[t0, t1, _, _, _, _, _, _, l0, l1]) = dns.get(after_name..after_name + 10) else { break };
        let data = after_name + 10;
        let len = usize::from(u16::from_be_bytes([l0, l1]));
        let Some(bytes) = dns.get(data..data + len) else { break };
        if let ([0, 1], &[a, b, c, d]) = ([t0, t1], bytes) {
            out.push(Ipv4Addr::new(a, b, c, d));
        }
        at = data + len;
    }
    out
}

/// Where the name that begins at `at` ends.
fn skip_name(dns: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *dns.get(at)? {
            0 => return Some(at + 1),
            n if n & 0xC0 == 0xC0 => return Some(at + 2),
            n => at += 1 + usize::from(n),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Rule;
    use crate::links::LinkKind;
    use crate::testutil::build_v4_udp;

    fn link(id: &str, v4: &str, is_default: bool) -> Link {
        Link {
            id: LinkId(id.into()),
            name: id.into(),
            kind: LinkKind::Ethernet,
            if_index: 1,
            v4: Some(v4.parse().unwrap()),
            v4_prefix: 24,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up: true,
            is_default,
        }
    }

    fn links() -> Vec<Link> {
        vec![link("eth", "192.168.1.5", true), link("phone", "172.20.10.3", false)]
    }

    fn name(s: &str) -> Vec<u8> {
        let mut out: Vec<u8> = s.split('.').flat_map(|p| [&[p.len() as u8], p.as_bytes()].concat()).collect();
        out.push(0);
        out
    }

    /// An answer about `host`: an alias, then `addrs`.
    fn answer(host: &str, addrs: &[&str]) -> Vec<u8> {
        let mut dns = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, addrs.len() as u8 + 1, 0, 0, 0, 0];
        dns.extend(name(host));
        dns.extend([0, 1, 0, 1]);
        let alias = name("cache.example");
        dns.extend([0xC0, 12, 0, 5, 0, 1, 0, 0, 0, 5, 0, alias.len() as u8]);
        dns.extend(&alias);
        for a in addrs {
            dns.extend(name("cache.example"));
            dns.extend([0, 1, 0, 1, 0, 0, 0, 5, 0, 4]);
            dns.extend(a.parse::<Ipv4Addr>().unwrap().octets());
        }
        build_v4_udp("8.8.8.8", "192.168.1.5", 53, 51000, &dns)
    }

    const HOST: &str = "lancache.steamcontent.com";

    #[test]
    fn a_cache_in_the_providers_network_is_hidden() {
        for (host, at) in [(HOST, "10.70.1.10"), ("LanCache.SteamContent.com", "172.16.0.9"), (HOST, "100.64.3.4")] {
            let mut pkt = answer(host, &[at]);
            let len = hide_provider_cache(&mut pkt, &links()).expect(at);
            let pkt = &pkt[..len];
            assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]) as usize, len, "IP length");
            assert_eq!(u16::from_be_bytes([pkt[24], pkt[25]]) as usize, len - 20, "UDP length");
            let dns = &pkt[28..];
            assert_eq!(dns[..12], [0x12, 0x34, 0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0], "no such name, same question");
            assert_eq!(dns[12..], [name(host), vec![0, 1, 0, 1]].concat());
        }
    }

    #[test]
    fn other_answers_stay() {
        let stays = |host: &str, addrs: &[&str]| {
            let mut pkt = answer(host, addrs);
            let before = pkt.clone();
            assert_eq!(hide_provider_cache(&mut pkt, &links()), None, "{host} {addrs:?}");
            assert_eq!(pkt, before);
        };
        stays(HOST, &["192.168.1.40"]); // a cache at home
        stays(HOST, &["93.184.1.1"]);
        stays(HOST, &[]);
        stays("lancache.sometimes-else.com", &["10.70.1.10"]);
        stays("www.example.com", &["10.70.1.10"]);
    }

    #[test]
    fn broken_answers_do_no_harm() {
        let whole = answer(HOST, &["10.70.1.10"]);
        for cut in 0..whole.len() {
            let mut pkt = whole[..cut].to_vec();
            hide_provider_cache(&mut pkt, &links());
            // Lengths that fit, but the message is cut off.
            if cut > 28 {
                let mut pkt = build_v4_udp("8.8.8.8", "192.168.1.5", 53, 51000, &whole[28..cut]);
                hide_provider_cache(&mut pkt, &links());
            }
        }
    }

    #[test]
    fn only_while_a_steam_rule_uses_another_connection() {
        let id = |s: &str| LinkId(s.into());
        let both = Target::Combined { links: vec![id("eth"), id("phone")], sticky_by_destination: true };
        let leaves = |rule: Rule, links: &[Link]| {
            steam_leaves_default(&Config { rules: vec![rule], ..Default::default() }, links)
        };
        let steam = |target| Rule::new(r"C:\Steam\Steam.exe", target);
        assert!(leaves(steam(Target::Link(id("phone"))), &links()));
        assert!(leaves(steam(both), &links()));
        assert!(!leaves(steam(Target::Link(id("eth"))), &links()));
        assert!(!leaves(Rule { paused: true, ..steam(Target::Link(id("phone"))) }, &links()));
        assert!(!leaves(Rule::new(r"C:\g\game.exe", Target::Link(id("phone"))), &links()));
        assert!(!leaves(steam(Target::Link(id("phone"))), &links()[..1]), "the phone is gone");
    }
}
