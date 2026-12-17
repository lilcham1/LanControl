//! State of the add/edit rule panel, without its drawing.

use crate::apps::{App, Kind};
use crate::config::{Rule, Target};
use crate::links::{Link, LinkId};
use crate::ui::model::{LinkState, filter_apps, link_state};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditorStep {
    Program,
    Connection,
}

/// One card of the connection step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice<'a> {
    pub id: &'a LinkId,
    /// `None` if [`LinkState::Missing`].
    pub link: Option<&'a Link>,
    pub state: LinkState,
    pub selected: bool,
}

#[derive(Debug)]
pub struct RuleEditor {
    pub step: EditorStep,
    /// Index of the rule being edited; `None` for a new one.
    pub editing: Option<usize>,
    pub program: Option<PathBuf>,
    /// See [`Rule`], of which these are parts.
    name: Option<String>,
    folder: Option<PathBuf>,
    paused: bool,
    /// The app picked has an anti-cheat that may object to LanControl.
    pub strict_anticheat: bool,
    pub search: String,
    /// In click order. All of these are part of the rule.
    pub selected: Vec<LinkId>,
    pub sticky: bool,
    apps: Vec<App>,
    /// Every connection that has been part of the rule: the targets it came
    /// with, then those picked in this panel. They can be ticked whatever
    /// their state, so a wrong click can always be taken back. One put into
    /// `selected` directly is added when it is unticked.
    known: Vec<LinkId>,
}

impl RuleEditor {
    pub fn new_rule(apps: Vec<App>) -> Self {
        RuleEditor {
            step: EditorStep::Program,
            editing: None,
            program: None,
            name: None,
            folder: None,
            paused: false,
            strict_anticheat: false,
            search: String::new(),
            selected: Vec::new(),
            sticky: true,
            apps,
            known: Vec::new(),
        }
    }

    /// Opens rule number `index`, its program fixed and every one of its
    /// targets selected, those that are down or missing included.
    pub fn edit(index: usize, rule: &Rule) -> Self {
        let (targets, sticky) = match &rule.target {
            Target::Link(id) => (std::slice::from_ref(id), true),
            Target::Combined { links, sticky_by_destination } => (links.as_slice(), *sticky_by_destination),
        };
        let mut selected: Vec<LinkId> = Vec::new();
        for id in targets {
            if !selected.contains(id) {
                selected.push(id.clone());
            }
        }
        RuleEditor {
            step: EditorStep::Connection,
            editing: Some(index),
            program: Some(rule.program.clone()),
            name: rule.name.clone(),
            folder: rule.folder.clone(),
            paused: rule.paused,
            sticky,
            known: selected.clone(),
            selected,
            ..Self::new_rule(Vec::new())
        }
    }

    /// Unticks `id`, or ticks it if it is usable or was part of the rule
    /// before. Any other connection is refused: nothing happens.
    pub fn toggle(&mut self, id: LinkId, links: &[Link]) {
        let (selected, known) = (self.selected.contains(&id), self.known.contains(&id));
        if !selected && !known && !links.iter().any(|l| l.id == id && l.usable()) {
            return;
        }
        if !known {
            self.known.push(id.clone());
        }
        if selected {
            self.selected.retain(|s| *s != id);
        } else {
            self.selected.push(id);
        }
    }

    /// The games, apps and programs that match the search.
    pub fn visible_apps(&self) -> Vec<&App> {
        filter_apps(&self.apps, &self.search)
    }

    /// All that can be searched and picked.
    pub fn apps(&self) -> &[App] {
        &self.apps
    }

    /// A new list to pick from. What was picked before stays.
    pub fn set_apps(&mut self, apps: Vec<App>) {
        self.apps = apps;
    }

    /// Makes it a rule for the one program at `path` and goes on to the
    /// connection. Does nothing when editing: what a rule is for is fixed.
    pub fn choose_program(&mut self, path: PathBuf) {
        if self.editing.is_none() {
            // A program picked by hand, in a game's folder, is that game.
            let strict = self.apps.iter().any(|a| {
                a.strict_anticheat && (a.program == path || a.folder.as_ref().is_some_and(|f| path.starts_with(f)))
            });
            (self.name, self.folder, self.strict_anticheat) = (None, None, strict);
            self.program = Some(path);
            self.next();
        }
    }

    /// As [`choose_program`](Self::choose_program), for all that `app` is.
    pub fn choose_app(&mut self, app: &App) {
        if self.editing.is_none() {
            self.name = (app.kind != Kind::Program).then(|| app.name.clone());
            self.folder = app.folder.clone();
            self.strict_anticheat = app.strict_anticheat;
            self.program = Some(app.program.clone());
            self.next();
        }
    }

    /// On to the connection, once there is a program.
    pub fn next(&mut self) {
        if self.program.is_some() {
            self.step = EditorStep::Connection;
        }
    }

    /// Back to the program. Does nothing when editing.
    pub fn back(&mut self) {
        if self.editing.is_none() {
            self.step = EditorStep::Program;
        }
    }

    /// The connections to show, in the order of `links` (as on screen), then
    /// the missing ones: every usable one, plus those that are or were
    /// part of the rule, whatever their state.
    pub fn choices<'a>(&'a self, links: &'a [Link]) -> Vec<Choice<'a>> {
        let choice = |id: &'a LinkId, link: Option<&'a Link>| {
            let state = link_state(link);
            let selected = self.selected.contains(id);
            let shown = selected || state == LinkState::Usable || self.known.contains(id);
            shown.then_some(Choice { id, link, state, selected })
        };
        let mut missing: Vec<&LinkId> = Vec::new();
        // Known ones first, so that unticking one does not move it.
        for id in self.known.iter().chain(&self.selected) {
            if !missing.contains(&id) && links.iter().all(|l| l.id != *id) {
                missing.push(id);
            }
        }
        let present = links.iter().filter_map(|l| choice(&l.id, Some(l)));
        present.chain(missing.into_iter().filter_map(|id| choice(id, None))).collect()
    }

    /// What the selection means: every selected connection, whatever its
    /// state, in the order of [`choices`](Self::choices). `None` if nothing
    /// is selected.
    pub fn target(&self, links: &[Link]) -> Option<Target> {
        let mut ids: Vec<LinkId> = self.choices(links).iter().filter(|c| c.selected).map(|c| c.id.clone()).collect();
        match ids.len() {
            0 => None,
            1 => ids.pop().map(Target::Link),
            _ => Some(Target::Combined { links: ids, sticky_by_destination: self.sticky }),
        }
    }

    pub fn can_save(&self, links: &[Link]) -> bool {
        self.program.is_some() && self.target(links).is_some()
    }

    /// The rule to save, if [`can_save`](Self::can_save).
    pub fn rule(&self, links: &[Link]) -> Option<Rule> {
        Some(Rule { target: self.target(links)?, ..self.draft()? })
    }

    /// The rule as far as it is known without its connections.
    pub fn draft(&self) -> Option<Rule> {
        let target = Target::Combined { links: Vec::new(), sticky_by_destination: self.sticky };
        let rule = Rule::new(self.program.clone()?, target);
        Some(Rule { name: self.name.clone(), folder: self.folder.clone(), paused: self.paused, ..rule })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkKind;
    use crate::ui::harness::programs;
    use std::net::Ipv4Addr;

    fn id(s: &str) -> LinkId {
        LinkId(s.into())
    }

    fn link(name: &str, up: bool) -> Link {
        Link {
            id: id(name),
            name: format!("{name} name"),
            kind: LinkKind::Ethernet,
            if_index: 1,
            v4: Some(Ipv4Addr::new(192, 168, 1, 20)),
            v4_prefix: 24,
            v6: None,
            v6_other: Vec::new(),
            has_gateway: true,
            up,
            is_default: false,
        }
    }

    /// A and B are usable, C is down.
    fn links() -> Vec<Link> {
        vec![link("A", true), link("B", true), link("C", false)]
    }

    fn combined(ids: &[&str], sticky: bool) -> Target {
        Target::Combined { links: ids.iter().map(|s| id(s)).collect(), sticky_by_destination: sticky }
    }

    fn rule(target: Target) -> Rule {
        Rule::new(r"C:\g\game.exe", target)
    }

    fn new_editor() -> RuleEditor {
        RuleEditor::new_rule(programs(["chrome.exe", "steam.exe"]))
    }

    fn states(ed: &RuleEditor, links: &[Link]) -> Vec<(String, LinkState, bool)> {
        ed.choices(links).into_iter().map(|c| (c.id.0.clone(), c.state, c.selected)).collect()
    }

    #[test]
    fn a_new_rule_starts_with_the_program_then_the_connection() {
        let mut ed = new_editor();
        assert_eq!((ed.step, ed.editing, ed.sticky), (EditorStep::Program, None, true));
        assert_eq!(ed.visible_apps().len(), 2);
        ed.search = "STEAM".into();
        assert_eq!(ed.visible_apps()[0].name, "steam.exe");
        ed.choose_program(r"C:\p\steam.exe".into());
        assert_eq!(ed.step, EditorStep::Connection);
        ed.toggle(id("A"), &links());
        ed.back();
        assert_eq!(ed.step, EditorStep::Program);
        assert_eq!(ed.selected, [id("A")], "going back keeps the choice");
    }

    #[test]
    fn a_rule_for_an_app_is_for_its_folder_and_keeps_that_when_edited() {
        let dota = App {
            name: "Dota 2".into(),
            program: r"C:\d\bin\dota2.exe".into(),
            folder: Some(r"C:\d".into()),
            kind: Kind::Game,
            running: false,
            strict_anticheat: true,
        };
        let mut ed = new_editor();
        ed.choose_app(&dota);
        assert!(ed.step == EditorStep::Connection && ed.strict_anticheat);
        ed.toggle(id("A"), &links());
        let rule = ed.rule(&links()).unwrap();
        let file = Rule::new(r"C:\d\bin\dota2.exe", Target::Link(id("A")));
        assert_eq!(rule, Rule { name: Some("Dota 2".into()), folder: Some(r"C:\d".into()), ..file });

        let paused = Rule { paused: true, ..rule };
        let mut again = RuleEditor::edit(0, &paused);
        assert_eq!(again.rule(&links()), Some(paused.clone()));
        again.toggle(id("B"), &links());
        assert_eq!(again.rule(&links()), Some(Rule { target: combined(&["A", "B"], true), ..paused }));

        // Another pick leaves nothing of it.
        ed.back();
        ed.choose_app(&App { kind: Kind::Program, folder: None, strict_anticheat: false, ..dota.clone() });
        assert_eq!(ed.rule(&links()), Some(Rule::new(dota.program.clone(), Target::Link(id("A")))));
        ed.back();
        ed.choose_app(&dota);
        ed.back();
        ed.next();
        assert_eq!(ed.draft().unwrap().label(), "Dota 2", "Next keeps it");
        ed.back();
        ed.choose_program(r"C:\x.exe".into());
        assert_eq!(ed.rule(&links()), Some(Rule::new(r"C:\x.exe", Target::Link(id("A")))));
    }

    #[test]
    fn one_selection_is_link_target() {
        let mut ed = new_editor();
        ed.toggle(id("B"), &links());
        assert_eq!(ed.target(&links()), Some(Target::Link(id("B"))));
    }

    #[test]
    fn two_selections_are_combined_in_link_order_with_sticky() {
        let mut ed = new_editor();
        ed.toggle(id("B"), &links());
        ed.toggle(id("A"), &links());
        assert_eq!(ed.selected, [id("B"), id("A")], "click order");
        assert_eq!(ed.target(&links()), Some(combined(&["A", "B"], true)));
        ed.sticky = false;
        assert_eq!(ed.target(&links()), Some(combined(&["A", "B"], false)));
    }

    #[test]
    fn new_rule_cannot_select_an_unusable_link() {
        let mut no_gateway = link("N", true);
        no_gateway.has_gateway = false;
        let links = [links(), vec![no_gateway]].concat();
        for other in ["C", "N", "gone"] {
            let mut ed = new_editor();
            ed.choose_program(r"C:\x.exe".into());
            ed.toggle(id(other), &links);
            assert!(ed.selected.is_empty(), "{other}");
            assert!(!ed.can_save(&links), "{other}");
        }
        assert_eq!(
            states(&new_editor(), &links),
            [("A".into(), LinkState::Usable, false), ("B".into(), LinkState::Usable, false)],
            "an unusable link is not offered"
        );
    }

    #[test]
    fn editing_cannot_add_an_unusable_link_either() {
        let r = rule(Target::Link(id("A")));
        let mut ed = RuleEditor::edit(0, &r);
        ed.toggle(id("C"), &links());
        assert_eq!(ed.rule(&links()), Some(r));
    }

    /// A tether that flickers must neither disable Save nor drop out of the
    /// rule.
    #[test]
    fn a_pick_that_goes_down_or_away_stays_in_the_rule() {
        let down = vec![link("A", true), link("B", false), link("C", false)];
        let away = vec![link("A", true), link("C", false)];
        for (now, state) in [(down, LinkState::Down), (away, LinkState::Missing)] {
            let mut ed = new_editor();
            ed.choose_program(r"C:\x.exe".into());
            ed.toggle(id("B"), &links());
            assert_eq!(ed.target(&now), Some(Target::Link(id("B"))), "{state:?}");
            ed.toggle(id("A"), &links());
            assert!(ed.can_save(&now));
            assert_eq!(ed.target(&now), Some(combined(&["A", "B"], true)), "{state:?}");
            assert_eq!(states(&ed, &now), [("A".into(), LinkState::Usable, true), ("B".into(), state, true)]);

            // Unticked by mistake, it stays on show and can be ticked again.
            ed.toggle(id("B"), &now);
            assert_eq!(ed.target(&now), Some(Target::Link(id("A"))));
            assert_eq!(states(&ed, &now)[1], ("B".into(), state, false));
            ed.toggle(id("B"), &now);
            assert_eq!(ed.target(&now), Some(combined(&["A", "B"], true)), "{state:?}");
        }
    }

    #[test]
    fn edit_preselects_present_targets_and_fixes_program() {
        let rule = rule(combined(&["A", "gone"], false));
        let mut ed = RuleEditor::edit(3, &rule);
        assert_eq!((ed.step, ed.editing, ed.sticky), (EditorStep::Connection, Some(3), false));
        assert_eq!(ed.program.as_deref(), Some(rule.program.as_path()));
        assert_eq!(ed.selected, [id("A"), id("gone")]);
        assert_eq!(ed.rule(&links()), Some(rule.clone()));
        ed.back();
        assert_eq!(ed.step, EditorStep::Connection);
        ed.choose_program(r"C:\other.exe".into());
        assert_eq!(ed.program, Some(rule.program));
    }

    #[test]
    fn down_and_missing_targets_stay_until_unticked() {
        let mut ed = RuleEditor::edit(0, &rule(combined(&["gone2", "C", "gone1", "B"], true)));
        assert_eq!(ed.target(&links()), Some(combined(&["B", "C", "gone2", "gone1"], true)), "on-screen order, missing last");
        assert!(ed.can_save(&links()));
        let want = [
            ("A".into(), LinkState::Usable, false),
            ("B".into(), LinkState::Usable, true),
            ("C".into(), LinkState::Down, true),
            ("gone2".into(), LinkState::Missing, true),
            ("gone1".into(), LinkState::Missing, true),
        ];
        assert_eq!(states(&ed, &links()), want);

        ed.toggle(id("gone2"), &links());
        ed.toggle(id("C"), &links());
        assert_eq!(ed.target(&links()), Some(combined(&["B", "gone1"], true)));
        // Still shown, so a wrong click can be taken back.
        assert_eq!(states(&ed, &links())[2], ("C".into(), LinkState::Down, false));
        ed.toggle(id("C"), &links());
        assert_eq!(ed.target(&links()), Some(combined(&["B", "C", "gone1"], true)));
    }

    #[test]
    fn a_link_rule_whose_link_is_gone_can_be_saved_as_it_was() {
        let r = rule(Target::Link(id("gone")));
        let ed = RuleEditor::edit(0, &r);
        assert!(ed.sticky, "on by default if a second link is picked");
        assert_eq!(ed.rule(&links()), Some(r));
    }

    #[test]
    fn a_target_listed_twice_is_selected_once() {
        let ed = RuleEditor::edit(0, &rule(combined(&["A", "A"], true)));
        assert_eq!(ed.selected, [id("A")]);
    }

    #[test]
    fn a_selected_id_counts_however_it_got_there() {
        let mut ed = new_editor();
        ed.selected = vec![id("gone"), id("C"), id("A"), id("gone"), id("A")];
        assert_eq!(ed.target(&links()), Some(combined(&["A", "C", "gone"], true)));
        let want = [
            ("A".into(), LinkState::Usable, true),
            ("B".into(), LinkState::Usable, false),
            ("C".into(), LinkState::Down, true),
            ("gone".into(), LinkState::Missing, true),
        ];
        assert_eq!(states(&ed, &links()), want);

        ed.toggle(id("gone"), &links());
        assert_eq!(ed.target(&links()), Some(combined(&["A", "C"], true)), "unticked, both times it was there");
        assert_eq!(states(&ed, &links())[3], ("gone".into(), LinkState::Missing, false));
        ed.toggle(id("gone"), &links());
        assert_eq!(ed.target(&links()), Some(combined(&["A", "C", "gone"], true)), "can be taken back");
    }

    #[test]
    fn toggle_twice_deselects() {
        let mut ed = new_editor();
        ed.toggle(id("A"), &links());
        ed.toggle(id("A"), &links());
        assert!(ed.selected.is_empty());
        assert_eq!(ed.target(&links()), None);
    }

    #[test]
    fn cannot_save_without_program_or_target() {
        let mut ed = new_editor();
        assert!(!ed.can_save(&links()));
        ed.toggle(id("A"), &links());
        assert!(!ed.can_save(&links()), "no program");
        assert_eq!(ed.rule(&links()), None);
        ed.choose_program(r"C:\x.exe".into());
        assert!(ed.can_save(&links()));
        ed.toggle(id("A"), &links());
        assert!(!ed.can_save(&links()), "no target");
        assert_eq!(ed.rule(&links()), None);
    }
}
