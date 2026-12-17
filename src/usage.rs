//! How much data went over the phone this month, and when to warn.
//!
//! Windows counts the bytes of each adapter from when it appears. The last
//! count of a tethered phone is saved, so that what it used while LanControl was
//! closed is added at the next start. For a phone's Wi-Fi hotspot that is not
//! possible: the same adapter is also used at home.

use crate::config::write_atomic;
use crate::links::{Link, LinkId, LinkKind, Throughput};
use crate::{log_error, log_warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

/// Bytes in a gigabyte, as phone companies count.
pub const GB: u64 = 1_000_000_000;
/// The first warning comes at this percentage of the limit.
const EARLY: u8 = 80;
/// The month can start on the 1st to this day, which every month has.
pub const LAST_START_DAY: u8 = 28;

/// A day: year, month and day.
pub type Date = (u16, u8, u8);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// The month counted, named after the one it starts in: 202612.
    month: u32,
    /// Bytes, down and up.
    used: u64,
    /// The percentage of the limit that was last warned of.
    warned: u8,
    /// Windows' last count for each tethered phone.
    phones: BTreeMap<String, u64>,
    /// Windows' last count for other adapters, in this run only.
    #[serde(skip)]
    others: HashMap<LinkId, u64>,
}

/// Whether what goes over `link` is phone data: a tethered phone, or an
/// iPhone's hotspot, which always has the same addresses.
pub fn is_phone(link: &Link) -> bool {
    let hotspot = link.v4.is_some_and(|ip| {
        let [a, b, c, d] = ip.octets();
        (a, b, c) == (172, 20, 10) && d < 16
    });
    link.kind == LinkKind::Tether || hotspot
}

/// The month that `date` is in, if months start on `start_day`.
fn month(date: Date, start_day: u8) -> u32 {
    let (y, m, d) = date;
    let (y, m) = (u32::from(y), u32::from(m));
    match (d >= start_day, m) {
        (true, _) => y * 100 + m,
        (false, 1) => (y - 1) * 100 + 12,
        (false, _) => y * 100 + m - 1,
    }
}

pub fn today() -> Date {
    // SAFETY: plain Win32 call filling a returned struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear, t.wMonth as u8, t.wDay as u8)
}

pub fn default_path() -> PathBuf {
    crate::config::app_dir().join("usage.toml")
}

impl Usage {
    /// What was saved. A file that cannot be used counts as none.
    pub fn load(path: &Path) -> Usage {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    log_error!("phone data: {} could not be read: {e}", path.display());
                }
                return Usage::default();
            }
        };
        toml::from_str(&text).unwrap_or_else(|_| {
            log_warn!("phone data: {} was invalid; counting from 0", path.display());
            Usage::default()
        })
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &toml::to_string_pretty(self).map_err(io::Error::other)?)
    }

    /// Whether the two would be saved alike.
    pub fn same_file(&self, other: &Usage) -> bool {
        let saved = |u: &Usage| (u.month, u.used, u.warned);
        saved(self) == saved(other) && self.phones == other.phones
    }

    /// Bytes used this month.
    pub fn used(&self) -> u64 {
        self.used
    }

    /// Takes in Windows' counts of one second.
    pub fn count(&mut self, links: &[Link], counts: &HashMap<LinkId, Throughput>, date: Date, start_day: u8) {
        let month = month(date, start_day);
        if self.month != month {
            (self.month, self.used, self.warned) = (month, 0, 0);
        }
        for link in links {
            let Some(total) = counts.get(&link.id).map(|t| t.total_bytes) else { continue };
            let new = if link.kind == LinkKind::Tether {
                match self.phones.insert(link.id.0.clone(), total) {
                    Some(last) if total >= last => total - last,
                    // The phone was plugged in again, or the PC restarted:
                    // Windows began at 0.
                    Some(_) => total,
                    None => 0,
                }
            } else {
                self.others.insert(link.id.clone(), total).map_or(0, |last| total.saturating_sub(last))
            };
            if is_phone(link) {
                self.used = self.used.saturating_add(new);
            }
        }
    }

    /// Whether the window shows the counter.
    pub fn shown(&self, links: &[Link], limit_gb: Option<u32>) -> bool {
        self.used > 0 || limit_gb.is_some() || links.iter().any(|l| l.up && is_phone(l))
    }

    /// What to tell the user now, if anything; each warning comes once a month.
    pub fn warning(&mut self, limit_gb: Option<u32>) -> Option<String> {
        let limit = u64::from(limit_gb.filter(|gb| *gb > 0)?);
        let reached = match self.used / (limit * GB / 100) {
            100.. => 100,
            p if p >= EARLY.into() => EARLY,
            _ => 0,
        };
        if reached <= self.warned {
            return None;
        }
        self.warned = reached;
        let used = fmt_gb(self.used);
        Some(if reached == 100 {
            format!("Phone data limit reached: {used} of {limit} GB used this month. LanControl does not stop it.")
        } else {
            format!("Phone data: {used} of {limit} GB used this month")
        })
    }

    /// Takes in changed settings. `used` is what the user corrected the
    /// count to, if they did.
    pub fn set_up(&mut self, used: Option<u64>, date: Date, start_day: u8) {
        self.used = used.unwrap_or(self.used);
        // Another start day does not begin a new month.
        self.month = month(date, start_day);
        self.warned = 0;
    }
}

/// Gigabytes with one decimal ("3.2"), never rounded up.
pub fn fmt_gb(bytes: u64) -> String {
    let tenths = bytes / (GB / 10);
    format!("{}.{}", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Date = (2026, 12, 17);

    fn link(id: &str, kind: LinkKind, v4: [u8; 4]) -> Link {
        Link {
            id: LinkId(id.into()),
            name: id.into(),
            kind,
            if_index: 1,
            v4: Some(v4.into()),
            v4_prefix: 24,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up: true,
            is_default: false,
        }
    }

    fn phone() -> Link {
        link("phone", LinkKind::Tether, [172, 20, 10, 3])
    }

    fn wifi(v4: [u8; 4]) -> Link {
        link("wifi", LinkKind::WiFi, v4)
    }

    fn count(u: &mut Usage, link: &Link, total_bytes: u64, date: Date) {
        let counts = [(link.id.clone(), Throughput { total_bytes, ..Default::default() })].into();
        u.count(std::slice::from_ref(link), &counts, date, 1);
    }

    #[test]
    fn a_phone_is_counted_from_when_it_is_first_seen() {
        let mut u = Usage::default();
        for (total, used) in [(5000, 0), (5600, 600), (5600, 600), (6000, 1000)] {
            count(&mut u, &phone(), total, DAY);
            assert_eq!(u.used(), used);
        }
        // Plugged in again.
        count(&mut u, &phone(), 50, DAY);
        assert_eq!(u.used(), 1050);
    }

    #[test]
    fn what_a_phone_used_while_lancontrol_was_closed_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.toml");
        assert_eq!(Usage::load(&path), Usage::default());
        let mut u = Usage::default();
        count(&mut u, &phone(), 1000, DAY);
        count(&mut u, &phone(), 1500, DAY);
        u.save(&path).unwrap();
        let mut u = Usage::load(&path);
        count(&mut u, &phone(), 4500, DAY);
        assert_eq!(u.used(), 3500);
        std::fs::write(&path, "rubbish").unwrap();
        assert_eq!(Usage::load(&path), Usage::default());
    }

    #[test]
    fn wifi_counts_only_on_a_hotspot() {
        let (home, hotspot) = (wifi([192, 168, 1, 5]), wifi([172, 20, 10, 4]));
        let mut u = Usage::default();
        count(&mut u, &home, 1000, DAY);
        count(&mut u, &home, 9000, DAY);
        assert_eq!(u.used(), 0);
        count(&mut u, &hotspot, 9100, DAY);
        assert_eq!(u.used(), 100);
        // The count from before a restart of LanControl is not known.
        let mut u: Usage = toml::from_str(&toml::to_string(&u).unwrap()).unwrap();
        count(&mut u, &hotspot, 99_000, DAY);
        assert_eq!(u.used(), 100);
        assert!(!is_phone(&wifi([172, 20, 10, 16])) && !is_phone(&link("e", LinkKind::Ethernet, [10, 0, 0, 1])));
    }

    #[test]
    fn a_new_month_begins_at_0_on_its_day() {
        assert_eq!([month(DAY, 1), month(DAY, 17), month(DAY, 18)], [202612, 202612, 202611]);
        assert_eq!(month((2027, 1, 5), 10), 202612);
        let mut u = Usage::default();
        count(&mut u, &phone(), 0, DAY);
        count(&mut u, &phone(), 90 * GB, DAY);
        assert!(u.warning(Some(100)).is_some());
        count(&mut u, &phone(), 90 * GB + 7, (2027, 1, 1));
        assert_eq!(u.used(), 7);
        count(&mut u, &phone(), 180 * GB, (2027, 1, 2));
        assert!(u.warning(Some(100)).is_some(), "again in the new month");
    }

    #[test]
    fn each_warning_comes_once() {
        let mut u = Usage { used: 15_999_999_999, month: month(DAY, 1), ..Default::default() };
        assert_eq!(u.warning(Some(20)), None);
        u.used += 1;
        assert_eq!(u.warning(Some(20)).unwrap(), "Phone data: 16.0 of 20 GB used this month");
        assert_eq!(u.warning(Some(20)), None);
        u.used = 20 * GB;
        assert!(u.warning(Some(20)).unwrap().starts_with("Phone data limit reached: 20.0 of 20 GB"));
        u.used *= 2;
        assert_eq!(u.warning(Some(20)), None);
        assert_eq!((u.warning(None), u.warning(Some(0))), (None, None));
    }

    #[test]
    fn other_settings_keep_the_count_and_warn_again() {
        let mut u = Usage { used: 9 * GB, month: month(DAY, 1), ..Default::default() };
        assert!(u.warning(Some(10)).is_some());
        u.set_up(None, DAY, 20);
        u.count(&[], &HashMap::new(), DAY, 20);
        assert_eq!((u.month, u.used()), (202611, 9 * GB), "still the same month");
        assert!(u.warning(Some(10)).is_some());
        u.set_up(Some(GB), DAY, 1);
        assert_eq!((u.used(), u.warning(Some(10))), (GB, None));
    }

    #[test]
    fn gigabytes_have_one_decimal() {
        assert_eq!([0, 99_999_999, 3_290_000_000, 120 * GB].map(fmt_gb), ["0.0", "0.0", "3.2", "120.0"]);
    }
}
