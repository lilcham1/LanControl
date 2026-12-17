//! Chooses which link a new flow should use. Pure logic, no driver.

use crate::config::{Rule, Target};
use crate::links::{Link, LinkId, Throughput};
use crate::net::FiveTuple;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Default,
    Redirect { link: LinkId, local: IpAddr },
    FallbackToDefault { wanted: Vec<LinkId> },
}

/// Sticky map is cleared wholesale once it grows past this many entries
/// (bounded memory; the cost is only that some remotes get re-rolled).
const STICKY_CAP: usize = 4096;

/// Minimum weight, so the weights never sum to 0. Kept tiny: an absolute
/// floor (it was 1 Mbit/s) outweighs the spare capacity of a slow link's
/// neighbours. A busy link keeps a share through the cap/10 floor, and links
/// with no data at all tie at this value (an even split).
const MIN_WEIGHT: u64 = 1;

/// The least an unmeasured link's capacity is assumed to be: the level at
/// which the monitor calls any link busy.
const UNKNOWN_MIN_BPS: u64 = crate::links::BUSY_BPS;

type StickyKey = (Vec<LinkId>, IpAddr);

pub struct Picker {
    rng: StdRng,
    sticky: HashMap<StickyKey, LinkId>,
}

/// The rule's links that can carry a flow to `remote`: usable, with an
/// address of its family.
fn candidates<'a>(wanted: &[LinkId], remote: IpAddr, links: &'a [Link]) -> Vec<&'a Link> {
    let mut out: Vec<&Link> = Vec::with_capacity(wanted.len());
    for l in wanted.iter().filter_map(|id| links.iter().find(|l| &l.id == id)) {
        // A link listed twice counts once (it would get double weight).
        if l.usable() && l.addr_for(remote).is_some() && !out.iter().any(|o| o.id == l.id) {
            out.push(l);
        }
    }
    out
}

/// Whether `remote` is a host on the default link's own IPv4 subnet. Only a
/// link on that subnet too can reach it: a tether has no route to the LAN.
fn on_default_lan(remote: IpAddr, links: &[Link]) -> bool {
    links.iter().any(|l| l.is_default && l.usable() && l.on_link(remote))
}

/// The links `rule` wants, if none of them can carry `flow`: what
/// [`Picker::pick`] would return as [`Decision::FallbackToDefault`], without
/// picking (no state changes).
pub fn unavailable(rule: &Rule, flow: &FiveTuple, links: &[Link]) -> Option<Vec<LinkId>> {
    let wanted: Vec<LinkId> = match &rule.target {
        Target::Link(id) => vec![id.clone()],
        Target::Combined { links, .. } => links.clone(),
    };
    candidates(&wanted, flow.remote.ip(), links).is_empty().then_some(wanted)
}

/// Estimated capacity of each candidate link (bit/s), for spreading.
///
/// A measured link (it has carried sustained traffic) is as fast as its
/// peak rate. An unmeasured one is not taken to be slow: having carried
/// little says nothing about what it can carry. It counts as at least as
/// fast as the best measured candidate (or, if none is measured, the best
/// peak seen), and never below [`UNKNOWN_MIN_BPS`] (so background noise of a
/// few kbit/s cannot decide a cold start). A fresh start spreads evenly, an
/// idle fast link is not starved by a busy one, and a measured slow link
/// stays small next to an unknown one. The adapter's reported link speed
/// caps every estimate.
fn capacities(tps: &[Throughput]) -> Vec<u64> {
    let best_measured = tps.iter().filter(|t| t.measured).map(|t| t.max_seen_down_bps).max();
    let best = best_measured.unwrap_or_else(|| tps.iter().map(|t| t.max_seen_down_bps).max().unwrap_or(0));
    tps.iter()
        .map(|t| {
            let cap = if t.measured {
                t.max_seen_down_bps
            } else {
                t.max_seen_down_bps.max(best).max(UNKNOWN_MIN_BPS)
            };
            if t.link_speed_bps > 0 { cap.min(t.link_speed_bps) } else { cap }
        })
        .collect()
}

/// Exploration: of the weight total, each of the `n` candidates gets at
/// least `EXPLORE_PCT`% / `n`. A link estimated low (measured on a steady
/// stream that never filled it) still gets the occasional new flow, and a
/// bulk one among them raises its peak, so the estimate can recover. A truly
/// slow, saturated link stays at this small share.
fn explore_floor(mut weights: Vec<u64>) -> Vec<u64> {
    let n = weights.len() as u64;
    let total: u64 = weights.iter().sum();
    let floor = total / 100 * EXPLORE_PCT / n.max(1);
    for w in &mut weights {
        *w = (*w).max(floor);
    }
    weights
}

/// See [`explore_floor`]: 10% of the picks are spread over all candidates.
const EXPLORE_PCT: u64 = 10;

impl Picker {
    pub fn new(seed: u64) -> Picker {
        Picker { rng: StdRng::seed_from_u64(seed), sticky: HashMap::new() }
    }

    /// `free(flow, addr)`: whether the flow may be given the source `addr`.
    pub fn pick(
        &mut self,
        rule: &Rule,
        flow: &FiveTuple,
        links: &[Link],
        tp: &HashMap<LinkId, Throughput>,
        free: &dyn Fn(&FiveTuple, SocketAddr) -> bool,
    ) -> Decision {
        let (wanted, sticky_on): (Vec<LinkId>, bool) = match &rule.target {
            Target::Link(id) => (vec![id.clone()], false),
            Target::Combined { links, sticky_by_destination } => (links.clone(), *sticky_by_destination),
        };
        let remote = flow.remote.ip();
        let mut candidates = candidates(&wanted, remote, links);
        if candidates.is_empty() {
            return Decision::FallbackToDefault { wanted };
        }
        if on_default_lan(remote, links) {
            candidates.retain(|l| l.on_link(remote));
            if candidates.is_empty() {
                return Decision::Default;
            }
        }

        let chosen: &Link = if candidates.len() == 1 {
            candidates[0]
        } else {
            let key = (wanted, remote);
            let stuck = if sticky_on {
                self.sticky.get(&key).and_then(|id| candidates.iter().copied().find(|l| &l.id == id))
            } else {
                None
            };
            match stuck {
                Some(l) => l,
                None => {
                    let l = self.weighted(&candidates, tp);
                    if sticky_on {
                        if self.sticky.len() >= STICKY_CAP {
                            self.sticky.clear();
                        }
                        self.sticky.insert(key, l.id.clone());
                    }
                    l
                }
            }
        };

        if chosen.is_default {
            return Decision::Default;
        }
        let local = chosen.addr_for(remote).expect("candidate has family address");
        if !free(flow, SocketAddr::new(local, flow.local.port())) {
            return Decision::Default;
        }
        Decision::Redirect { link: chosen.id.clone(), local }
    }

    fn weighted<'a>(&mut self, cands: &[&'a Link], tp: &HashMap<LinkId, Throughput>) -> &'a Link {
        let tps: Vec<Throughput> = cands.iter().map(|l| tp.get(&l.id).copied().unwrap_or_default()).collect();
        let n = cands.len() as u64;
        let weights: Vec<u64> = capacities(&tps)
            .iter()
            .zip(&tps)
            .map(|(&cap, t)| {
                // Spare capacity. An unmeasured link's capacity is a guess,
                // so its current traffic is not taken off it (review R6):
                // background sync on the default link would otherwise push
                // most new flows off it on a cold start.
                let spare = if t.measured { cap.saturating_sub(t.down_bps) } else { cap };
                spare
                    .max(cap / 10)
                    .max(MIN_WEIGHT)
                    // Clamp so the sums below cannot overflow (the floor adds
                    // at most a tenth).
                    .min(u64::MAX / (2 * n))
            })
            .collect();
        let weights = explore_floor(weights);
        let total: u64 = weights.iter().sum();
        let mut roll = self.rng.random_range(0..total);
        for (l, w) in cands.iter().zip(&weights) {
            if roll < *w {
                return l;
            }
            roll -= w;
        }
        cands[cands.len() - 1]
    }

    /// Drop sticky entries that point at `id` (link went away or changed address).
    pub fn forget_link(&mut self, id: &LinkId) {
        self.sticky.retain(|_, v| v != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Proto;
    use crate::links::LinkKind;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn id(s: &str) -> LinkId {
        LinkId(s.into())
    }

    /// v4 = 192.168.<n>.2 where n is a per-id octet; v6 optional.
    fn link(name: &str, v4: Option<u8>, v6: bool, up: bool, default: bool) -> Link {
        Link {
            id: id(name),
            name: name.into(),
            kind: LinkKind::Other,
            if_index: 1,
            v4: v4.map(|n| Ipv4Addr::new(192, 168, n, 2)),
            v4_prefix: 0,
            v6: v6.then(|| Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, v4.unwrap_or(1) as u16)),
            v6_other: Vec::new(),
            has_gateway: true,
            up,
            is_default: default,
        }
    }

    fn flow4(remote: [u8; 4]) -> FiveTuple {
        FiveTuple {
            proto: Proto::Tcp,
            local: "10.0.0.5:50000".parse().unwrap(),
            remote: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(remote)), 443),
        }
    }

    fn flow6() -> FiveTuple {
        FiveTuple {
            proto: Proto::Tcp,
            local: "[fd00::5]:50000".parse().unwrap(),
            remote: "[2001:db8::1]:443".parse().unwrap(),
        }
    }

    fn rule_link(name: &str) -> Rule {
        Rule::new("C:\\a.exe", Target::Link(id(name)))
    }

    fn rule_combined(names: &[&str], sticky: bool) -> Rule {
        Rule::new(
            "C:\\a.exe",
            Target::Combined {
                links: names.iter().map(|n| id(n)).collect(),
                sticky_by_destination: sticky,
            },
        )
    }

    /// Measured links: (name, down, max seen).
    fn tp(entries: &[(&str, u64, u64)]) -> HashMap<LinkId, Throughput> {
        entries
            .iter()
            .map(|(n, down, max)| {
                (id(n), Throughput { down_bps: *down, up_bps: 0, max_seen_down_bps: *max, measured: true, ..Default::default() })
            })
            .collect()
    }

    fn free(_: &FiveTuple, _: SocketAddr) -> bool {
        true
    }

    #[test]
    fn single_link_redirects() {
        let links = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let mut p = Picker::new(1);
        let d = p.pick(&rule_link("tether"), &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &free);
        assert_eq!(
            d,
            Decision::Redirect { link: id("tether"), local: "192.168.2.2".parse().unwrap() }
        );
    }

    #[test]
    fn rule_to_default_link_is_default() {
        let links = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let mut p = Picker::new(1);
        let d = p.pick(&rule_link("wifi"), &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &free);
        assert_eq!(d, Decision::Default);
    }

    #[test]
    fn down_link_falls_back() {
        let links = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, false, false)];
        let mut p = Picker::new(1);
        let d = p.pick(&rule_link("tether"), &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &free);
        assert_eq!(d, Decision::FallbackToDefault { wanted: vec![id("tether")] });
    }

    #[test]
    fn link_without_gateway_or_missing_falls_back() {
        let mut t = link("tether", Some(2), false, true, false);
        t.has_gateway = false;
        let links = [link("wifi", Some(1), false, true, true), t];
        let mut p = Picker::new(1);
        let d = p.pick(&rule_combined(&["tether", "gone"], false), &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &free);
        assert_eq!(d, Decision::FallbackToDefault { wanted: vec![id("tether"), id("gone")] });
    }

    #[test]
    fn ipv6_flow_skips_ipv4_only_link() {
        let links = [link("wifi", Some(1), true, true, true), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["wifi", "tether"], false);
        let mut p = Picker::new(1);
        for _ in 0..200 {
            let d = p.pick(&rule, &flow6(), &links, &HashMap::new(), &free);
            assert_eq!(d, Decision::Default);
        }
    }

    #[test]
    fn combined_weights_follow_spare_capacity() {
        let links = [link("eth", Some(1), false, true, false), link("tether", Some(2), false, true, false)];
        // eth: max 100M, using 90M -> spare 10M. tether: max 100M, using 10M -> spare 90M.
        let t = tp(&[("eth", 90_000_000, 100_000_000), ("tether", 10_000_000, 100_000_000)]);
        let rule = rule_combined(&["eth", "tether"], false);
        let mut p = Picker::new(1);
        let mut tether = 0;
        for _ in 0..10_000 {
            match p.pick(&rule, &flow4([1, 1, 1, 1]), &links, &t, &free) {
                Decision::Redirect { link, .. } if link == id("tether") => tether += 1,
                Decision::Redirect { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        let share = tether as f64 / 10_000.0;
        assert!((0.85..=0.95).contains(&share), "share {share}");
    }

    #[test]
    fn missing_throughput_floors_weight_so_link_still_chosen() {
        let links = [link("eth", Some(1), false, true, false), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "tether"], false);
        let mut p = Picker::new(7);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            if let Decision::Redirect { link, .. } = p.pick(&rule, &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &free) {
                seen.insert(link);
            }
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn sticky_reuses_link_for_same_remote() {
        let links = [link("eth", Some(1), false, true, false), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "tether"], true);
        let mut p = Picker::new(3);
        let first = p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free);
        for _ in 0..100 {
            assert_eq!(p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free), first);
        }
        // Other remotes still spread.
        let mut seen = std::collections::HashSet::new();
        for i in 0..200u8 {
            if let Decision::Redirect { link, .. } = p.pick(&rule, &flow4([9, 9, 9, i]), &links, &HashMap::new(), &free) {
                seen.insert(link);
            }
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn forget_link_clears_sticky_entries() {
        let links = [link("eth", Some(1), false, true, false), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "tether"], true);
        let mut p = Picker::new(3);
        let first = p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free);
        let Decision::Redirect { link: chosen, .. } = first else { panic!() };
        p.forget_link(&chosen);
        // Over many re-picks the other link must be reachable again for this remote.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            p.forget_link(&id("eth"));
            p.forget_link(&id("tether"));
            if let Decision::Redirect { link, .. } = p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free) {
                seen.insert(link);
            }
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn unavailable_matches_pick_fallback() {
        let up = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let down = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, false, false)];
        assert_eq!(unavailable(&rule_link("tether"), &flow4([1, 1, 1, 1]), &up), None);
        assert_eq!(unavailable(&rule_link("tether"), &flow4([1, 1, 1, 1]), &down), Some(vec![id("tether")]));
        // Missing family: no candidate either, as `pick` sees it.
        assert_eq!(unavailable(&rule_link("tether"), &flow6(), &up), Some(vec![id("tether")]));
        let mut p = Picker::new(1);
        assert_eq!(
            p.pick(&rule_link("tether"), &flow4([1, 1, 1, 1]), &down, &HashMap::new(), &free),
            Decision::FallbackToDefault { wanted: vec![id("tether")] }
        );
    }

    /// Picks `n` flows (distinct ports) and counts those that went to `name`.
    fn share_of(p: &mut Picker, rule: &Rule, links: &[Link], t: &HashMap<LinkId, Throughput>, name: &str, n: u16) -> u16 {
        let mut hits = 0;
        for i in 0..n {
            let mut f = flow4([1, 1, 1, 1]);
            f.local.set_port(40_000 + i);
            let d = p.pick(rule, &f, links, t, &free);
            let to_name = match d {
                Decision::Redirect { link, .. } => link == id(name),
                Decision::Default => links.iter().any(|l| l.is_default && l.id == id(name)),
                other => panic!("unexpected {other:?}"),
            };
            hits += u16::from(to_name);
        }
        hits
    }

    #[test]
    fn cold_start_spreads_over_an_idle_default_link_and_a_recently_busy_one() {
        // The live run: Combined [Ethernet 3 (default, idle, fast), Wi-Fi 2],
        // right after a download had measured Wi-Fi at about 8 Mbit/s.
        // Ethernet had carried nothing, so it counted as slow and got ~10%.
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let t: HashMap<LinkId, Throughput> = [
            (id("eth"), Throughput { link_speed_bps: 1_000_000_000, ..Default::default() }),
            (id("wifi"), Throughput { max_seen_down_bps: 8_000_000, measured: true, ..Default::default() }),
        ]
        .into();
        let rule = rule_combined(&["eth", "wifi"], false);
        let mut p = Picker::new(42);
        let eth = share_of(&mut p, &rule, &links, &t, "eth", 100);
        assert!((35..=65).contains(&eth), "eth got {eth} of 100");
    }

    #[test]
    fn fresh_start_with_nothing_measured_spreads_evenly() {
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "wifi"], false);
        let mut p = Picker::new(7);
        let eth = share_of(&mut p, &rule, &links, &HashMap::new(), "eth", 100);
        assert!((35..=65).contains(&eth), "eth got {eth} of 100");
        // Some background traffic on one link, nothing measured: still even.
        let t: HashMap<LinkId, Throughput> =
            [(id("eth"), Throughput { down_bps: 300_000, max_seen_down_bps: 900_000, ..Default::default() })].into();
        let eth = share_of(&mut p, &rule, &links, &t, "eth", 100);
        assert!((35..=65).contains(&eth), "eth got {eth} of 100");
    }

    #[test]
    fn background_traffic_on_an_unmeasured_link_does_not_push_flows_off_it() {
        // Review R6: 1.9 Mbit/s of background sync on the unmeasured default
        // link, nothing measured anywhere: still an even split.
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "wifi"], false);
        let mut p = Picker::new(11);
        let t: HashMap<LinkId, Throughput> =
            [(id("eth"), Throughput { down_bps: 1_900_000, max_seen_down_bps: 1_900_000, ..Default::default() })].into();
        let eth = share_of(&mut p, &rule, &links, &t, "eth", 200);
        assert!((70..=130).contains(&eth), "eth got {eth} of 200");
        // A measured link's traffic still counts against it.
        let t: HashMap<LinkId, Throughput> = [(
            id("eth"),
            Throughput { down_bps: 9_000_000, max_seen_down_bps: 10_000_000, measured: true, ..Default::default() },
        )]
        .into();
        let eth = share_of(&mut p, &rule, &links, &t, "eth", 200);
        assert!(eth < 70, "busy measured eth got {eth} of 200");
    }

    #[test]
    fn a_link_listed_twice_is_not_weighted_twice() {
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "wifi", "wifi", "wifi"], false);
        assert_eq!(candidates(&[id("wifi"), id("eth"), id("wifi")], flow4([1, 1, 1, 1]).remote.ip(), &links).len(), 2);
        let mut p = Picker::new(5);
        let eth = share_of(&mut p, &rule, &links, &HashMap::new(), "eth", 200);
        assert!((70..=130).contains(&eth), "eth got {eth} of 200");
    }

    #[test]
    fn the_sticky_map_is_cleared_at_its_cap() {
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "wifi"], true);
        let mut p = Picker::new(3);
        for i in 0..STICKY_CAP as u32 {
            let _ = p.pick(&rule, &flow4((0x0b00_0000 + i).to_be_bytes()), &links, &HashMap::new(), &free);
        }
        assert_eq!(p.sticky.len(), STICKY_CAP);
        let _ = p.pick(&rule, &flow4([12, 0, 0, 1]), &links, &HashMap::new(), &free);
        assert_eq!(p.sticky.len(), 1, "cleared, then the new remote added");
    }

    #[test]
    fn learning_shifts_flows_away_from_the_link_that_proved_slow() {
        let links = [link("eth", Some(1), false, true, true), link("wifi", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "wifi"], false);
        // Both measured, idle: Ethernet 100 Mbit/s, Wi-Fi 8 Mbit/s.
        let t = tp(&[("eth", 0, 100_000_000), ("wifi", 0, 8_000_000)]);
        let mut p = Picker::new(42);
        let wifi = share_of(&mut p, &rule, &links, &t, "wifi", 100);
        assert!(wifi <= 20, "wifi got {wifi} of 100");
        assert!(wifi >= 1, "a slow link still gets some flows");
        // Ethernet now saturated: Wi-Fi's 8 Mbit/s spare against Ethernet's
        // floor (a tenth of its capacity) gives Wi-Fi about 44%.
        let t = tp(&[("eth", 99_000_000, 100_000_000), ("wifi", 0, 8_000_000)]);
        let busy = share_of(&mut p, &rule, &links, &t, "wifi", 100);
        assert!((30..=60).contains(&busy), "wifi got {busy} of 100");
    }

    /// `secs` one-second samples of a link downloading at a steady `bps`,
    /// through the monitor's tracker; returns the last report.
    fn steady(id_: &str, bps: u64, secs: u64) -> Throughput {
        let mut r = crate::links::RateTracker::new();
        let t0 = std::time::Instant::now();
        let mut rx = 0u64;
        let mut last = Throughput::default();
        for n in 0..=secs {
            last = r.sample(&id(id_), rx, 0, 0, false, t0 + std::time::Duration::from_secs(n));
            rx += bps / 8;
        }
        last
    }

    #[test]
    fn slow_saturated_link_is_learned_and_gets_a_small_share() {
        // Review R4: a tether saturated at 1.5 Mbit/s never reached the 2 Mbit/s
        // "busy" level, stayed optimistic for ever and got ~50% of new flows.
        let links = [link("eth", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "tether"], false);
        let mut slow = steady("tether", 1_500_000, 10);
        assert!(slow.measured, "sustained traffic at its own ceiling is a measurement");
        // Still saturated by our flows.
        slow.down_bps = 1_500_000;
        // Fast idle Ethernet, measured earlier at 100 Mbit/s.
        let mut fast = steady("eth", 100_000_000, 10);
        fast.down_bps = 0;
        let t: HashMap<LinkId, Throughput> = [(id("eth"), fast), (id("tether"), slow)].into();
        let mut p = Picker::new(42);
        let tether = share_of(&mut p, &rule, &links, &t, "tether", 100);
        assert!(tether <= 10, "tether got {tether} of 100");
        // Ethernet idle but never measured: the slow link still gets a small share.
        let t: HashMap<LinkId, Throughput> = [(id("tether"), slow)].into();
        let tether = share_of(&mut p, &rule, &links, &t, "tether", 100);
        assert!(tether <= 20, "tether got {tether} of 100 next to an unmeasured idle link");
    }

    #[test]
    fn link_measured_low_by_a_steady_stream_keeps_a_share_and_recovers() {
        // Review R5: a steady 0.5 Mbit/s game stream on the tether got it
        // measured at 0.5 Mbit/s; it then got ~0.05% of new flows, never a
        // bulk one, and Combined stopped spreading for the session.
        let links = [link("eth", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let rule = rule_combined(&["eth", "tether"], false);
        let mut r = crate::links::RateTracker::new();
        let t0 = std::time::Instant::now();
        let mut rx = 0u64;
        let mut tether = Throughput::default();
        let mut sample = |r: &mut crate::links::RateTracker, n: u64, bps: u64| {
            rx += bps / 8;
            r.sample(&id("tether"), rx, 0, 0, false, t0 + std::time::Duration::from_secs(n))
        };
        for n in 0..=10 {
            tether = sample(&mut r, n, 500_000);
        }
        assert!(tether.measured);
        assert_eq!(tether.max_seen_down_bps, 500_000);
        let mut fast = steady("eth", 100_000_000, 10);
        fast.down_bps = 0;
        let t: HashMap<LinkId, Throughput> = [(id("eth"), fast), (id("tether"), tether)].into();
        let mut p = Picker::new(42);
        let low = share_of(&mut p, &rule, &links, &t, "tether", 1000);
        assert!((25..=80).contains(&low), "exploration share: tether got {low} of 1000");
        // One of those flows is a bulk download that runs at 50 Mbit/s: the
        // estimate rises (never capped by the earlier plateau).
        for n in 11..=13 {
            tether = sample(&mut r, n, 50_000_000);
        }
        assert_eq!(tether.max_seen_down_bps, 50_000_000);
        tether.down_bps = 0;
        let t: HashMap<LinkId, Throughput> = [(id("eth"), fast), (id("tether"), tether)].into();
        let back = share_of(&mut p, &rule, &links, &t, "tether", 1000);
        // Spare-proportional: 50 / (100 + 50) = 1/3.
        assert!((260..=410).contains(&back), "recovered: tether got {back} of 1000");
    }

    #[test]
    fn exploration_floor() {
        assert_eq!(explore_floor(vec![1000, 0]), vec![1000, 50]);
        assert_eq!(explore_floor(vec![1000, 80]), vec![1000, 80], "above the floor: unchanged");
        assert_eq!(explore_floor(vec![900, 50, 50]), vec![900, 50, 50]);
        assert_eq!(explore_floor(vec![1000, 0, 0]), vec![1000, 33, 33]);
        assert_eq!(explore_floor(vec![1, 1]), vec![1, 1]);
        let big = u64::MAX / 4;
        let w = explore_floor(vec![big, 0]);
        assert!(w.iter().try_fold(0u64, |a, &b| a.checked_add(b)).is_some());
    }

    #[test]
    fn capacity_estimates() {
        const M: u64 = 1_000_000;
        let m = |max: u64| Throughput { max_seen_down_bps: max * M, measured: true, ..Default::default() };
        let u = |max: u64| Throughput { max_seen_down_bps: max * M, ..Default::default() };
        let mbit = |v: Vec<u64>| v.into_iter().map(|c| c / 100_000).collect::<Vec<_>>(); // in 0.1 Mbit/s
        // Unmeasured: at least the best measured.
        assert_eq!(mbit(capacities(&[m(8), u(0)])), vec![80, 80]);
        assert_eq!(mbit(capacities(&[m(8), u(20)])), vec![80, 200], "its own peak if higher");
        // Nothing measured: the best peak seen, for all.
        assert_eq!(mbit(capacities(&[u(3), u(0)])), vec![30, 30]);
        // Never below the busy level, so noise cannot decide a cold start.
        assert_eq!(mbit(capacities(&[u(0), u(0)])), vec![20, 20]);
        let noise = Throughput { max_seen_down_bps: 50_000, ..Default::default() };
        assert_eq!(mbit(capacities(&[noise, u(0)])), vec![20, 20]);
        // Measured: its peak, even when below another's or below the busy level.
        assert_eq!(mbit(capacities(&[m(100), m(8)])), vec![1000, 80]);
        let slow = Throughput { max_seen_down_bps: 1_500_000, measured: true, ..Default::default() };
        assert_eq!(mbit(capacities(&[slow, u(0)])), vec![15, 20]);
        // The adapter's link speed caps any estimate.
        let capped = Throughput { link_speed_bps: 5 * M, ..u(0) };
        assert_eq!(mbit(capacities(&[m(8), capped])), vec![80, 50]);
    }

    #[test]
    fn sticky_not_shared_between_rules() {
        let links = [
            link("a", Some(1), false, true, false),
            link("b", Some(2), false, true, false),
            link("c", Some(3), false, true, false),
        ];
        let r1 = rule_combined(&["a", "b"], true);
        let r2 = rule_combined(&["b", "c"], true);
        let mut p = Picker::new(5);
        let _ = p.pick(&r1, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free);
        // r2 must be able to choose c even though r1 may have stuck on b.
        let mut seen_c = false;
        for i in 0..100u8 {
            if let Decision::Redirect { link, .. } = p.pick(&r2, &flow4([7, 7, 7, i]), &links, &HashMap::new(), &free) {
                seen_c |= link == id("c");
            }
        }
        assert!(seen_c);
    }

    /// `link` with its address's /24 known.
    fn lan(mut l: Link, host: u8) -> Link {
        l.v4_prefix = 24;
        l.v4 = l.v4.map(|a| Ipv4Addr::new(a.octets()[0], a.octets()[1], a.octets()[2], host));
        l
    }

    #[test]
    fn a_lan_host_is_sent_only_over_links_on_that_lan() {
        // Ethernet (default) and Wi-Fi on 192.168.10.0/24, a tether elsewhere.
        let links = [
            lan(link("eth", Some(10), false, true, true), 20),
            lan(link("wifi", Some(10), false, true, false), 30),
            lan(link("tether", Some(44), false, true, false), 2),
        ];
        let nas = flow4([192, 168, 10, 5]);
        let mut p = Picker::new(3);
        let mut pick = |rule: &Rule, flow: &FiveTuple| p.pick(rule, flow, &links, &HashMap::new(), &free);
        let wifi = Decision::Redirect { link: id("wifi"), local: "192.168.10.30".parse().unwrap() };
        assert_eq!(pick(&rule_link("wifi"), &nas), wifi, "reachable on-link: the rule holds");
        assert_eq!(pick(&rule_link("tether"), &nas), Decision::Default, "not reachable, and no notice");
        assert_eq!(pick(&rule_combined(&["wifi", "tether"], false), &nas), wifi, "only Wi-Fi counts");
        assert_eq!(pick(&rule_combined(&["eth", "tether"], false), &nas), Decision::Default);
        // Combined over both LAN links spreads, and never picks the tether.
        let all = rule_combined(&["eth", "wifi", "tether"], false);
        let got: Vec<Decision> = (0..200).map(|_| pick(&all, &nas)).collect();
        assert!(got.contains(&wifi) && got.contains(&Decision::Default));
        assert!(got.iter().all(|d| *d == wifi || *d == Decision::Default), "{got:?}");
        // Hosts elsewhere are not affected.
        assert!(matches!(pick(&rule_link("tether"), &flow4([1, 1, 1, 1])), Decision::Redirect { .. }));
    }

    #[test]
    fn collision_falls_back_to_default() {
        let links = [link("wifi", Some(1), false, true, true), link("tether", Some(2), false, true, false)];
        let mut p = Picker::new(1);
        let not_taken = |f: &FiveTuple, addr: SocketAddr| {
            !(f.proto == Proto::Tcp && addr == "192.168.2.2:50000".parse().unwrap())
        };
        let d = p.pick(&rule_link("tether"), &flow4([1, 1, 1, 1]), &links, &HashMap::new(), &not_taken);
        assert_eq!(d, Decision::Default);
    }

    #[test]
    fn huge_max_seen_does_not_overflow_weight_sum() {
        let links = [link("a", Some(1), false, true, false), link("b", Some(2), false, true, false)];
        let t = tp(&[("a", 0, u64::MAX), ("b", 0, u64::MAX)]);
        let rule = rule_combined(&["a", "b"], false);
        let mut p = Picker::new(1);
        for _ in 0..100 {
            assert!(matches!(p.pick(&rule, &flow4([1, 1, 1, 1]), &links, &t, &free), Decision::Redirect { .. }));
        }
    }

    #[test]
    fn down_above_max_seen_floors_weight() {
        let links = [link("a", Some(1), false, true, false), link("b", Some(2), false, true, false)];
        let t = tp(&[("a", 500, 100), ("b", 500, 100)]);
        let rule = rule_combined(&["a", "b"], false);
        let mut p = Picker::new(1);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            if let Decision::Redirect { link, .. } = p.pick(&rule, &flow4([1, 1, 1, 1]), &links, &t, &free) {
                seen.insert(link);
            }
        }
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn sticky_entry_for_down_link_is_not_reused() {
        let mut links = [link("a", Some(1), false, true, false), link("b", Some(2), false, true, false)];
        let rule = rule_combined(&["a", "b"], true);
        let mut p = Picker::new(3);
        let Decision::Redirect { link: first, .. } = p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free) else { panic!() };
        for l in links.iter_mut().filter(|l| l.id == first) {
            l.up = false;
        }
        let other = if first == id("a") { id("b") } else { id("a") };
        for _ in 0..20 {
            let d = p.pick(&rule, &flow4([8, 8, 8, 8]), &links, &HashMap::new(), &free);
            assert_eq!(d, Decision::Redirect { link: other.clone(), local: if other == id("a") { "192.168.1.2".parse().unwrap() } else { "192.168.2.2".parse().unwrap() } });
        }
    }
}
