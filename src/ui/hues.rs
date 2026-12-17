//! Which colour stands for which connection.

use crate::config::Config;
use crate::links::{Link, LinkId};
use crate::ui::model::target_links;
use crate::ui::theme::{self, FIRST_HUES, HUE_COUNT};
use eframe::egui::Color32;

/// Hands out the connection colours: a connection keeps the one it got for as
/// long as LanControl runs, and no two on screen share one while there are no
/// more than [`HUE_COUNT`].
///
/// It stores places in the palette, not colours, so a connection keeps its
/// hue when Windows switches between light and dark.
#[derive(Clone, Debug, Default)]
pub struct LinkHues {
    /// In the order they were handed out.
    given: Vec<(LinkId, usize)>,
}

/// Where the search for a hue begins, so that most connections get the same
/// one after a restart. FNV-1a, spelled out because std's hasher may change
/// between releases.
fn home(id: &LinkId) -> usize {
    let h = id.0.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    ((h ^ (h >> 32)) % HUE_COUNT as u64) as usize
}

/// All hues in the order in which `id` is offered them: the first ones of the
/// palette, from its own on, then the others as they are listed there.
fn preferences(id: &LinkId) -> impl Iterator<Item = usize> {
    let home = home(id);
    (0..FIRST_HUES).map(move |n| (home + n) % FIRST_HUES).chain(FIRST_HUES..HUE_COUNT)
}

impl LinkHues {
    /// Gives a hue to every connection that is shown and has none: the rules'
    /// targets, missing ones too, then the links that are up. Call it after
    /// every change of either, before drawing.
    ///
    /// A down link that no rule uses gets none: Windows often lists several.
    pub fn assign(&mut self, links: &[Link], config: &Config) {
        let targets = || config.rules.iter().flat_map(|r| target_links(&r.target));
        let up = links.iter().filter(|l| l.up).map(|l| &l.id);
        for id in targets().chain(up) {
            if self.index(id).is_none() {
                let in_rule = |id: &LinkId| targets().any(|t| t == id);
                let present = |id: &LinkId| links.iter().find(|l| &l.id == id);
                let hue = self.free(id).or_else(|| self.reclaim(|id| in_rule(id) || present(id).is_some()));
                let shown = |id: &LinkId| in_rule(id) || present(id).is_some_and(|l| l.up);
                let hue = hue.unwrap_or_else(|| self.least_used(id, shown));
                self.given.push((id.clone(), hue));
            }
        }
    }

    /// The colour of `id` in the light or the dark mode.
    pub fn color(&self, id: &LinkId, dark: bool) -> Color32 {
        theme::link_hue(self.index(id).unwrap_or_else(|| home(id)), dark)
    }

    fn index(&self, id: &LinkId) -> Option<usize> {
        self.given.iter().find(|(have, _)| have == id).map(|(_, hue)| *hue)
    }

    fn free(&self, id: &LinkId) -> Option<usize> {
        preferences(id).find(|hue| self.given.iter().all(|(_, used)| used != hue))
    }

    /// Takes back the oldest hue that only connections not `wanted` have.
    fn reclaim(&mut self, wanted: impl Fn(&LinkId) -> bool) -> Option<usize> {
        let gone = |hue: usize| self.given.iter().all(|(id, h)| *h != hue || !wanted(id));
        let hue = self.given.iter().map(|(_, hue)| *hue).find(|&hue| gone(hue))?;
        self.given.retain(|(_, h)| *h != hue);
        Some(hue)
    }

    /// The hue that the fewest `shown` connections have.
    fn least_used(&self, id: &LinkId, shown: impl Fn(&LinkId) -> bool) -> usize {
        let users = |hue: usize| {
            let all = self.given.iter().filter(|(_, h)| *h == hue);
            (all.clone().filter(|(id, _)| shown(id)).count(), all.count())
        };
        preferences(id).min_by_key(|&hue| users(hue)).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Rule, Target};
    use crate::ui::harness::link;
    use std::collections::HashSet;

    fn id(n: u32) -> LinkId {
        link(n, "", true).id
    }

    fn rules(targets: &[&[u32]]) -> Config {
        let rule = |ids: &&[u32]| {
            let target = match ids {
                [one] => Target::Link(id(*one)),
                ids => Target::Combined { links: ids.iter().map(|n| id(*n)).collect(), sticky_by_destination: true },
            };
            Rule::new("a.exe", target)
        };
        Config { rules: targets.iter().map(rule).collect(), ..Default::default() }
    }

    fn up(ids: impl IntoIterator<Item = u32>) -> Vec<Link> {
        ids.into_iter().map(|n| link(n, "", true)).collect()
    }

    fn hues(h: &LinkHues, ids: impl IntoIterator<Item = u32>) -> Vec<Option<usize>> {
        ids.into_iter().map(|n| h.index(&id(n))).collect()
    }

    fn distinct(hues: &[Option<usize>]) -> usize {
        hues.iter().flatten().collect::<HashSet<_>>().len()
    }

    #[test]
    fn the_first_choice_is_the_same_in_every_run_and_release() {
        let id = |s: &str| LinkId(s.into());
        let a = home(&id("{3F2A1B7C-5D4E-4F60-8A91-B2C3D4E5F601}"));
        let b = home(&id("{9C1D2E3F-4A5B-4C6D-9E7F-80112233445B}"));
        assert_eq!((a, b), (2, 5));
        let mut all: Vec<usize> = preferences(&id("{x}")).collect();
        assert!(all[..FIRST_HUES].iter().all(|h| *h < FIRST_HUES), "{all:?}");
        all.sort_unstable();
        assert_eq!(all, (0..HUE_COUNT).collect::<Vec<_>>());
    }

    #[test]
    fn two_ids_with_the_same_first_choice_get_different_hues() {
        let twin = (2..).find(|n| home(&id(*n)) == home(&id(1))).unwrap();
        let mut h = LinkHues::default();
        h.assign(&up([1, twin]), &Config::default());
        assert_eq!(distinct(&hues(&h, [1, twin])), 2);
        assert_ne!(h.color(&id(1), true), h.color(&id(twin), true));
    }

    #[test]
    fn up_to_eight_connections_all_differ_and_few_use_only_the_best_hues() {
        for start in 0..50 {
            let mut h = LinkHues::default();
            for n in 1..=8 {
                h.assign(&up(start..start + n), &Config::default());
                let have = hues(&h, start..start + n);
                assert_eq!(distinct(&have), n as usize);
                assert!(have.iter().flatten().all(|i| *i < FIRST_HUES.max(n as usize)), "{have:?}");
            }
        }
    }

    #[test]
    fn a_connection_keeps_its_hue_while_unplugged() {
        let mut h = LinkHues::default();
        let none = Config::default();
        h.assign(&up([1, 2, 3]), &none);
        let before = hues(&h, [1, 2, 3]);
        h.assign(&up([1, 3]), &none);
        h.assign(&up([4, 1, 3]), &none);
        assert!(!before.contains(&h.index(&id(4))), "the hue of 2 is kept for it");
        h.assign(&up([4, 2, 1, 3]), &none);
        assert_eq!(hues(&h, [1, 2, 3]), before);
    }

    #[test]
    fn a_rule_coming_or_going_changes_no_hue() {
        let mut h = LinkHues::default();
        h.assign(&up([1, 2]), &rules(&[&[2], &[9]]));
        let before = hues(&h, [1, 2, 9]);
        h.assign(&up([1, 2]), &Config::default());
        h.assign(&up([1, 2]), &rules(&[&[1, 9]]));
        assert_eq!(hues(&h, [1, 2, 9]), before);
    }

    #[test]
    fn unused_down_adapters_take_no_hue() {
        let mut links: Vec<Link> = (10..30).map(|n| link(n, "", false)).collect();
        links.extend(up(1..=7));
        let mut h = LinkHues::default();
        h.assign(&links, &rules(&[&[12]]));
        assert_eq!(h.given.len(), 8);
        assert_eq!(distinct(&hues(&h, [1, 2, 3, 4, 5, 6, 7, 12])), 8);
    }

    #[test]
    fn the_order_is_rules_first_then_links() {
        let mut h = LinkHues::default();
        h.assign(&up([1, 2, 3]), &rules(&[&[3, 8], &[2]]));
        let order: Vec<LinkId> = h.given.iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(order, [id(3), id(8), id(2), id(1)]);
    }

    #[test]
    fn a_missing_rule_target_keeps_its_hue_reserved() {
        let cfg = rules(&[&[50]]);
        let mut h = LinkHues::default();
        h.assign(&[], &cfg);
        let reserved = h.index(&id(50));
        assert!(reserved.is_some());
        h.assign(&up(1..=7), &cfg);
        h.assign(&up(1..=12), &cfg);
        assert_eq!(h.index(&id(50)), reserved);
        let taken = hues(&h, 1..=7);
        assert!(!taken.contains(&reserved) && distinct(&taken) == 7, "{taken:?}");
    }

    #[test]
    fn a_ninth_connection_takes_the_hue_of_one_that_is_gone() {
        let none = Config::default();
        let mut h = LinkHues::default();
        h.assign(&up(1..=8), &none);
        let before = hues(&h, 1..=8);
        h.assign(&up([1, 2, 3, 5, 6, 7, 8]), &none); // 4 is gone
        h.assign(&up([1, 2, 3, 5, 6, 7, 8, 9]), &none);
        assert_eq!(h.index(&id(9)), before[3]);
        assert_eq!(h.index(&id(4)), None, "the old entry is dropped");
        assert_eq!(hues(&h, [1, 2, 3, 5, 6, 7, 8]), [&before[..3], &before[4..]].concat());
    }

    #[test]
    fn beyond_eight_the_least_used_hue_is_shared_and_none_changes() {
        let mut h = LinkHues::default();
        let mut before = Vec::new();
        for n in 1..=24 {
            h.assign(&up(1..=n), &Config::default());
            let now = hues(&h, 1..=n);
            assert_eq!(now[..before.len()], before[..], "{n}");
            assert!(now.iter().all(Option::is_some));
            before = now;
        }
        for hue in 0..HUE_COUNT {
            assert_eq!(before.iter().filter(|h| **h == Some(hue)).count(), 3, "evenly shared");
        }
    }

    /// A shared hue is taken back only when all who have it are gone.
    #[test]
    fn a_shared_hue_is_not_taken_from_one_still_here() {
        let none = Config::default();
        let mut h = LinkHues::default();
        h.assign(&up(1..=9), &none); // 9 shares with one of the others
        let twin = (1..=8).find(|n| h.index(&id(*n)) == h.index(&id(9))).unwrap();
        let without = up((1..=10).filter(|n| *n != twin));
        h.assign(&without, &none);
        let have = hues(&h, (1..=10).filter(|n| *n != twin));
        assert_eq!(distinct(&have), 8);
        assert!(have.iter().all(Option::is_some));
    }
}
