//! IP addresses as text. Every address the window shows is made here, and
//! comes out as a mask until the user asks to see them.

use crate::links::Link;
use std::net::IpAddr;
use std::ops::Range;

/// Stands in for every address. Always the same, so that it gives away
/// neither the length nor whether it is an IPv4 or IPv6 address.
pub const MASK: &str = "••••••••";

/// Whether the window shows IP addresses. Hidden by default, and never saved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Addresses {
    #[default]
    Hidden,
    Shown,
}

impl Addresses {
    pub fn toggle(&mut self) {
        *self = match self {
            Addresses::Hidden => Addresses::Shown,
            Addresses::Shown => Addresses::Hidden,
        };
    }

    /// `link`'s address as it may be shown now, or why it has none.
    pub fn of(self, link: &Link) -> String {
        if !link.up {
            return "Not connected".into();
        }
        match link.v4.map(IpAddr::from).or(link.v6.map(IpAddr::from)) {
            Some(_) if self == Addresses::Hidden => MASK.into(),
            Some(address) => address.to_string(),
            None => "No address".into(),
        }
    }

    /// `text`, written elsewhere (an error may quote a packet filter), with
    /// the addresses in it as they may be shown now.
    pub fn in_text(self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = 0;
        if self == Addresses::Hidden {
            while let Some(found) = next_address(text, rest) {
                out.push_str(&text[rest..found.start]);
                out.push_str(MASK);
                rest = found.end;
            }
        }
        out.push_str(&text[rest..]);
        out
    }
}

/// No address is longer than this as text.
const LONGEST: usize = "ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255".len();

/// The first address in `text` from byte `from` on, as long as it goes. When
/// in doubt ("version 1.2.3.4") it is one.
fn next_address(text: &str, from: usize) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let part = |i: usize| bytes.get(i).is_some_and(|b| b.is_ascii_hexdigit() || matches!(b, b'.' | b':'));
    let word = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_alphanumeric);
    (from..bytes.len()).filter(|&start| part(start)).find_map(|start| {
        let limit = bytes.len().min(start + LONGEST);
        let end = (start..limit).find(|&i| !part(i)).unwrap_or(limit);
        (start + 1..=end).rev().map(|end| start..end).find(|r| match text[r.clone()].parse() {
            Ok(IpAddr::V4(_)) => true,
            // Not the "d::f" of "std::fs".
            Ok(IpAddr::V6(_)) => !(r.start > 0 && word(r.start - 1)) && !word(r.end),
            Err(_) => false,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::harness::link;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn with(v4: Option<&str>, v6: Option<&str>) -> Link {
        let v6 = v6.map(|a| a.parse::<Ipv6Addr>().unwrap());
        Link { v4: v4.map(|a| a.parse::<Ipv4Addr>().unwrap()), v6, ..link(1, "Wi-Fi", true) }
    }

    #[test]
    fn addresses_are_hidden_by_default() {
        assert_eq!(Addresses::default(), Addresses::Hidden);
    }

    #[test]
    fn every_address_has_the_same_mask() {
        let long = "2001:db8:1234:5678:9abc:def0:1234:5678";
        let links = [with(Some("1.1.1.1"), None), with(Some("192.168.100.200"), None), with(None, Some("::1")), with(None, Some(long))];
        for (l, shown) in links.iter().zip(["1.1.1.1", "192.168.100.200", "::1", long]) {
            assert_eq!(Addresses::Hidden.of(l), MASK);
            assert_eq!(Addresses::Shown.of(l), shown);
        }
    }

    #[test]
    fn having_no_address_is_not_hidden() {
        let down = Link { up: false, ..with(Some("1.1.1.1"), None) };
        for addresses in [Addresses::Hidden, Addresses::Shown] {
            assert_eq!(addresses.of(&with(None, None)), "No address");
            assert_eq!(addresses.of(&down), "Not connected");
        }
    }

    #[test]
    fn addresses_in_a_text_are_masked() {
        let m = MASK;
        for (text, want) in [
            // As in the engine's error when a packet filter cannot be opened.
            ("(ip.SrcAddr == 192.168.1.20 or ipv6.SrcAddr == 2001:db8::7)", format!("(ip.SrcAddr == {m} or ipv6.SrcAddr == {m})")),
            ("at 10.0.0.1: failed. From 10.0.0.2, 10.0.0.3.", format!("at {m}: failed. From {m}, {m}.")),
            ("10.0.0.1:443 [fe80::1]:443 fe80::1%12 10.0.0.0/24", format!("{m}:443 [{m}]:443 {m}%12 {m}/24")),
            ("::ffff:10.0.0.1", m.to_string()),
            ("fe80::", m.to_string()),
        ] {
            assert_eq!(Addresses::Hidden.in_text(text), want);
            assert_eq!(Addresses::Shown.in_text(text), text);
        }
    }

    #[test]
    fn other_text_is_left_alone() {
        for text in [
            "",
            "iPhone back, steam.exe using it again",
            "LanControl 0.1.0 at 12:30:45 (os error 5)",
            r"Not saved: C:\Users\a\config.toml.bad-2026.1",
            "std::fs::read: é… 3.5 MB",
        ] {
            assert_eq!(Addresses::Hidden.in_text(text), text);
        }
    }
}
