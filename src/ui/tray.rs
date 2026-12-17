//! Tray icon and its Show/Quit menu.

use crate::ui::model::Status;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// What the user asked for through the tray.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    show_id: MenuId,
    quit_id: MenuId,
}

/// 32x32 RGBA icon: two diagonal halves, coloured while routing is active
/// and the same in greys while it is not.
pub fn icon_rgba_for(active: bool) -> Vec<u8> {
    const N: u32 = 32;
    let mut px = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let rgb = if x + y < N { [0x1e, 0x88, 0xe5] } else { [0xfb, 0x8c, 0x00] };
            let [r, g, b] = if active { rgb } else { [luma(rgb); 3] };
            px.extend_from_slice(&[r, g, b, 0xff]);
        }
    }
    px
}

/// How bright a colour looks, as a grey level (Rec. 601 weights).
fn luma([r, g, b]: [u8; 3]) -> u8 {
    ((u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000) as u8
}

/// How the tray shows `status`: whether the icon is the coloured one, and the
/// tooltip. Only while Wirefork routes is it coloured, so not yet at the start.
pub fn look(status: Status) -> (bool, &'static str) {
    match status {
        Status::Starting => (false, "Wirefork — Starting…"),
        Status::RoutingOn => (true, "Wirefork — Routing on"),
        Status::NoRules => (false, "Wirefork — No rules"),
        Status::AllPaused => (false, "Wirefork — Rules paused"),
        Status::AntiCheat => (true, "Wirefork — Anti-cheat mode"),
        Status::RestartNeeded => (false, "Wirefork — Restart the PC for Anti-cheat mode"),
        Status::SteppedAside => (false, "Wirefork — Stepped aside after an error"),
    }
}

fn icon_for(active: bool) -> Result<tray_icon::Icon, String> {
    tray_icon::Icon::from_rgba(icon_rgba_for(active), 32, 32).map_err(|e| e.to_string())
}

impl Tray {
    /// Must be called on the UI thread (the one running the event loop).
    pub fn new() -> Result<Tray, String> {
        let menu = Menu::new();
        let show = MenuItem::new("Show", true, None);
        let quit = MenuItem::new("Quit", true, None);
        menu.append_items(&[&show, &quit]).map_err(|e| e.to_string())?;
        let (active, tooltip) = look(Status::Starting);
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(tooltip)
            .with_icon(icon_for(active)?)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Tray { icon: tray, show_id: show.id().clone(), quit_id: quit.id().clone() })
    }

    /// Shows whether routing is active, through the icon's colour and the
    /// tooltip. Must be called on the UI thread.
    ///
    /// Fails while there is no taskbar (Wirefork can start before Explorer
    /// does, and Explorer can restart), and is then lost: the tray keeps
    /// showing the old state. So do not call it directly but through
    /// [`TrayState::update`], which tries again. After an error either half
    /// may have changed.
    pub fn set_state(&self, active: bool, tooltip: &str) -> Result<(), String> {
        icon_then_tooltip(
            || self.icon.set_icon(Some(icon_for(active)?)).map_err(|e| e.to_string()),
            || self.icon.set_tooltip(Some(tooltip)).map_err(|e| e.to_string()),
        )
    }

    /// Drains pending tray and menu events.
    pub fn poll(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            out.extend(menu_action(&ev.id, &self.show_id, &self.quit_id));
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            out.extend(icon_action(&ev));
        }
        out
    }
}

/// Runs both, but the second only if the first worked: while Explorer hangs,
/// each call can block the UI thread. The error says which one failed.
fn icon_then_tooltip(
    icon: impl FnOnce() -> Result<(), String>,
    tooltip: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    icon().map_err(|e| format!("icon: {e}"))?;
    tooltip().map_err(|e| format!("tooltip: {e}"))
}

/// How long to wait before a failed update of the tray is tried again, the
/// first time and at most.
const TRAY_RETRY: Duration = Duration::from_secs(1);
const TRAY_RETRY_MAX: Duration = Duration::from_secs(30);

/// A tray is replaced after this many failed updates in a row (3 s), and each
/// further one after one more, up to so many more (31 s).
const REBUILD_AFTER: u32 = 3;
const REBUILD_LATER: u32 = 3;

/// The pause after this many failed attempts in a row: twice as long each time.
fn retry_pause(failures: u32) -> Duration {
    let doubled = 2u32.saturating_pow(failures.saturating_sub(1));
    TRAY_RETRY.saturating_mul(doubled).min(TRAY_RETRY_MAX)
}

/// Decides when the tray must be updated: on a change, and again while that
/// fails, after pauses that grow from 1 s to 30 s. Starts with nothing shown,
/// so the first state is always sent. A tray that keeps failing has to be
/// replaced: Windows can refuse the icon when it is made, which `tray-icon`
/// does not report, and then no update ever works.
#[derive(Debug, Default)]
pub struct TrayState {
    wanted: Option<(bool, String)>,
    /// What the tray surely shows; `None` if unknown.
    shown: Option<(bool, String)>,
    /// When the last attempt at `wanted` ended, if it failed.
    failed_at: Option<Instant>,
    /// Failed attempts since the last one that worked.
    failures: u32,
    /// Trays made since then.
    rebuilds: u32,
}

impl TrayState {
    /// Sets what the tray should show. Cheap enough for every frame.
    pub fn want(&mut self, active: bool, tooltip: &str) {
        if self.wanted.as_ref().is_none_or(|(a, t)| (*a, t.as_str()) != (active, tooltip)) {
            self.wanted = Some((active, tooltip.to_string()));
            self.failed_at = None;
        }
    }

    /// Calls `set` (that is, [`Tray::set_state`]) if an update is due.
    /// Returns how long to wait before calling this again for a retry, or
    /// `None` if the tray is up to date. A failure is logged the first time
    /// only, until something else is wanted.
    ///
    /// `clock` is `Instant::now`. It is read again after `set`, which can
    /// block for seconds: the pause runs from the end of the attempt, so that
    /// the window stays usable in between.
    pub fn update(
        &mut self,
        clock: impl Fn() -> Instant,
        set: impl FnOnce(bool, &str) -> Result<(), String>,
    ) -> Option<Duration> {
        if self.wanted == self.shown {
            return None;
        }
        let (active, tooltip) = self.wanted.as_ref()?;
        if let Some(at) = self.failed_at {
            let wait = retry_pause(self.failures).saturating_sub(clock().saturating_duration_since(at));
            if !wait.is_zero() {
                return Some(wait);
            }
        }
        match set(*active, tooltip) {
            Ok(()) => {
                self.shown = self.wanted.clone();
                self.failed_at = None;
                self.failures = 0;
                if std::mem::take(&mut self.rebuilds) > 0 {
                    crate::log_info!("tray: the new icon works");
                }
                None
            }
            Err(e) => {
                if self.failed(clock()) && self.rebuilds == 0 {
                    crate::log_warn!("tray not updated, will keep trying: {e}");
                }
                Some(retry_pause(self.failures))
            }
        }
    }

    /// Whether to give up on the tray: drop it, make a new one, and then call
    /// [`rebuilt`](Self::rebuilt).
    pub fn rebuild_due(&self) -> bool {
        self.failures >= REBUILD_AFTER + self.rebuilds.min(REBUILD_LATER)
    }

    /// Starts over with a new tray, which shows nothing yet.
    pub fn rebuilt(&mut self) {
        if self.rebuilds == 0 {
            crate::log_warn!("tray still not updated: making the icon anew, as often as it takes");
        }
        *self = TrayState { rebuilds: self.rebuilds.saturating_add(1), ..Default::default() };
    }

    /// Notes a failed attempt; whether it is the first for this state. The
    /// icon may have changed and not the tooltip, so what is shown is no
    /// longer known: going back to the old state must send it again.
    fn failed(&mut self, now: Instant) -> bool {
        self.shown = None;
        self.failures = self.failures.saturating_add(1);
        self.failed_at.replace(now).is_none()
    }
}

fn menu_action(id: &MenuId, show: &MenuId, quit: &MenuId) -> Option<TrayAction> {
    if id == show {
        Some(TrayAction::Show)
    } else if id == quit {
        Some(TrayAction::Quit)
    } else {
        None
    }
}

/// A left click (on release) or left double-click shows the window; the
/// right button belongs to the menu.
fn icon_action(ev: &TrayIconEvent) -> Option<TrayAction> {
    match ev {
        TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
        | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => Some(TrayAction::Show),
        _ => None,
    }
}

/// What to do when the window is asked to close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Already quitting: let it close.
    Allow,
    /// Keep running in the tray.
    Hide,
    /// No tray icon to come back from: closing must really quit.
    Quit,
}

pub fn on_close_request(has_tray: bool, quitting: bool) -> CloseAction {
    match (quitting, has_tray) {
        (true, _) => CloseAction::Allow,
        (false, true) => CloseAction::Hide,
        (false, false) => CloseAction::Quit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tray_icon::{Rect, TrayIconId, dpi::PhysicalPosition};

    #[test]
    fn menu_items_map_to_their_actions() {
        let (show, quit) = (MenuId::new("a"), MenuId::new("b"));
        assert_eq!(menu_action(&MenuId::new("a"), &show, &quit), Some(TrayAction::Show));
        assert_eq!(menu_action(&MenuId::new("b"), &show, &quit), Some(TrayAction::Quit));
        assert_eq!(menu_action(&MenuId::new("c"), &show, &quit), None);
    }

    #[test]
    fn only_a_left_click_release_or_double_click_shows_the_window() {
        let id = || TrayIconId::new("t");
        let position = PhysicalPosition::new(0.0, 0.0);
        let click = |button, button_state| TrayIconEvent::Click {
            id: id(),
            position,
            rect: Rect::default(),
            button,
            button_state,
        };
        assert_eq!(icon_action(&click(MouseButton::Left, MouseButtonState::Up)), Some(TrayAction::Show));
        assert_eq!(icon_action(&click(MouseButton::Left, MouseButtonState::Down)), None);
        assert_eq!(icon_action(&click(MouseButton::Right, MouseButtonState::Up)), None);
        let double = |button| TrayIconEvent::DoubleClick { id: id(), position, rect: Rect::default(), button };
        assert_eq!(icon_action(&double(MouseButton::Left)), Some(TrayAction::Show));
        assert_eq!(icon_action(&double(MouseButton::Right)), None);
        assert_eq!(icon_action(&TrayIconEvent::Enter { id: id(), position, rect: Rect::default() }), None);
    }

    #[test]
    fn closing_hides_only_when_the_tray_can_bring_the_window_back() {
        assert_eq!(on_close_request(true, false), CloseAction::Hide);
        assert_eq!(on_close_request(false, false), CloseAction::Quit);
        assert_eq!(on_close_request(true, true), CloseAction::Allow);
        assert_eq!(on_close_request(false, true), CloseAction::Allow);
    }

    /// Plays `TrayState::update` against a tray that works or not, with a
    /// clock of its own.
    struct FakeTray {
        state: TrayState,
        start: Instant,
        works: bool,
        /// How long each call to the tray blocks, in ms.
        takes: u64,
        calls: Vec<(bool, String)>,
    }

    impl FakeTray {
        fn new(works: bool) -> FakeTray {
            FakeTray { state: TrayState::default(), start: Instant::now(), works, takes: 0, calls: Vec::new() }
        }

        /// Updates at `ms` after the start; the wait it asks for, in ms.
        fn update(&mut self, ms: u64) -> Option<u128> {
            let clock = Cell::new(self.start + Duration::from_millis(ms));
            let (works, takes, calls) = (self.works, self.takes, &mut self.calls);
            let set = |active, tooltip: &str| {
                clock.set(clock.get() + Duration::from_millis(takes));
                calls.push((active, tooltip.to_string()));
                if works { Ok(()) } else { Err("no taskbar".into()) }
            };
            self.state.update(|| clock.get(), set).map(|w| w.as_millis())
        }
    }

    #[test]
    fn the_first_state_is_sent_and_then_only_changes() {
        let mut t = FakeTray::new(true);
        assert_eq!(t.update(0), None);
        assert!(t.calls.is_empty(), "nothing wanted yet");
        t.state.want(true, "on");
        assert_eq!(t.update(0), None);
        t.state.want(true, "on");
        assert_eq!(t.update(16), None);
        t.state.want(true, "still on");
        t.update(32);
        t.state.want(false, "still on");
        t.update(48);
        t.update(5000);
        assert_eq!(t.calls, [(true, "on".into()), (true, "still on".into()), (false, "still on".into())]);
    }

    #[test]
    fn a_failure_is_tried_again_after_a_second_not_every_frame() {
        let mut t = FakeTray::new(false);
        t.state.want(false, "off");
        assert_eq!(t.update(0), Some(1000), "wake up for the retry");
        for ms in (16..1000).step_by(16) {
            t.state.want(false, "off");
            assert_eq!(t.update(ms), Some(1000 - u128::from(ms)));
        }
        assert_eq!(t.calls.len(), 1);
        t.works = true;
        assert_eq!(t.update(1000), None);
        assert_eq!(t.update(9000), None);
        assert_eq!(t.calls.len(), 2);
    }

    /// A hung Explorer lets each call time out. Counted from its start, the
    /// pause would be over at once and every frame would block again.
    #[test]
    fn the_pause_starts_when_the_failed_attempt_ends() {
        let mut t = FakeTray::new(false);
        t.takes = 5000;
        t.state.want(false, "off");
        assert_eq!(t.update(0), Some(1000));
        assert_eq!(t.update(5016), Some(984));
        assert_eq!(t.calls.len(), 1);
        t.update(6000);
        assert_eq!(t.calls.len(), 2);
    }

    #[test]
    fn the_pause_grows_to_a_limit_and_is_short_again_after_a_success() {
        let mut t = FakeTray::new(false);
        t.state.want(false, "off");
        let (mut ms, mut waits) = (0, Vec::new());
        for _ in 0..8 {
            let wait = t.update(ms).unwrap();
            waits.push(wait / 1000);
            ms += wait as u64;
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(t.calls.len(), 8);
        t.works = true;
        assert_eq!(t.update(ms), None);
        t.works = false;
        t.state.want(true, "on");
        assert_eq!(t.update(ms), Some(1000));
    }

    /// It is the tray that fails, not the state: a new one is worth one try
    /// at once, but not a fresh series of quick ones.
    #[test]
    fn a_change_while_failing_keeps_the_longer_pause() {
        let mut t = FakeTray::new(false);
        t.state.want(false, "off");
        assert_eq!(t.update(0), Some(1000));
        assert_eq!(t.update(1000), Some(2000));
        t.state.want(true, "on");
        assert_eq!(t.update(1016), Some(4000));
        assert_eq!(t.calls.len(), 3);
    }

    /// Windows can refuse the icon when it is made, as at logon, and then no
    /// update ever works.
    #[test]
    fn a_tray_that_keeps_failing_is_made_again_but_less_and_less_often() {
        let mut t = FakeTray::new(false);
        let (mut ms, mut last, mut gaps) = (0, 0, Vec::new());
        while gaps.len() < 6 {
            t.state.want(false, "off");
            let wait = t.update(ms).unwrap();
            if t.state.rebuild_due() {
                t.state.rebuilt();
                assert!(!t.state.rebuild_due());
                gaps.push((ms - last) / 1000);
                last = ms;
            } else {
                ms += wait as u64;
            }
            assert!(ms < 600_000, "never: {gaps:?}");
        }
        assert_eq!(gaps, [3, 7, 15, 31, 31, 31]);

        // A new tray gets the state at once, and one that works is kept.
        t.works = true;
        t.calls.clear();
        t.state.want(false, "off");
        assert_eq!(t.update(ms), None);
        assert_eq!(t.calls, [(false, "off".into())]);
        assert!(!t.state.rebuild_due());
        t.works = false;
        t.state.want(true, "on");
        for (after, due) in [(0, false), (1000, false), (3000, true)] {
            t.update(ms + after);
            assert_eq!(t.state.rebuild_due(), due, "{after} ms after it broke");
        }
    }

    #[test]
    fn the_number_of_failures_has_no_limit() {
        assert_eq!(retry_pause(1), TRAY_RETRY);
        assert_eq!(retry_pause(u32::MAX), TRAY_RETRY_MAX);
    }

    #[test]
    fn a_change_while_failing_is_tried_at_once() {
        let mut t = FakeTray::new(false);
        t.state.want(false, "off");
        t.update(0);
        t.state.want(true, "on");
        assert_eq!(t.update(16), Some(2000));
        assert_eq!(t.update(500), Some(1516), "the wait starts over");
        t.works = true;
        t.update(2016);
        assert_eq!(t.calls, [(false, "off".into()), (true, "on".into()), (true, "on".into())]);
    }

    /// The failed attempt may have changed the icon and not the tooltip, so
    /// the old state must be sent again even though it was shown before.
    #[test]
    fn changing_back_while_failing_sends_the_old_state_again() {
        let mut t = FakeTray::new(true);
        t.state.want(true, "on");
        t.update(0);
        t.works = false;
        t.state.want(false, "off");
        t.update(16);
        t.works = true;
        t.state.want(true, "on");
        assert_eq!(t.update(32), None);
        assert_eq!(t.calls, [(true, "on".into()), (false, "off".into()), (true, "on".into())]);
    }

    #[test]
    fn a_failure_is_logged_once_per_wanted_state() {
        let mut s = TrayState::default();
        let now = Instant::now();
        s.want(false, "off");
        assert!(s.failed(now));
        assert!(!s.failed(now));
        s.want(false, "off");
        assert!(!s.failed(now));
        s.want(true, "on");
        assert!(s.failed(now));
    }

    /// Each call may block until it times out, so the second is not made when
    /// the first has failed.
    #[test]
    fn the_tooltip_is_left_alone_when_the_icon_failed() {
        let err = |s: &str| Err(s.to_string());
        let tooltip_calls = Cell::new(0);
        let tooltip = |r: Result<(), String>| {
            tooltip_calls.set(tooltip_calls.get() + 1);
            r
        };
        assert_eq!(icon_then_tooltip(|| Ok(()), || tooltip(Ok(()))), Ok(()));
        assert_eq!(icon_then_tooltip(|| Ok(()), || tooltip(err("b"))), err("tooltip: b"));
        assert_eq!(tooltip_calls.get(), 2);
        assert_eq!(icon_then_tooltip(|| err("a"), || tooltip(Ok(()))), err("icon: a"));
        assert_eq!(tooltip_calls.get(), 2);
    }

    #[test]
    fn the_tray_is_coloured_only_while_routing() {
        assert_eq!(look(Status::RoutingOn), (true, "Wirefork — Routing on"));
        assert_eq!(look(Status::NoRules), (false, "Wirefork — No rules"));
        assert_eq!(look(Status::AllPaused), (false, "Wirefork — Rules paused"));
        assert_eq!(look(Status::AntiCheat), (true, "Wirefork — Anti-cheat mode"));
        assert_eq!(look(Status::RestartNeeded), (false, "Wirefork — Restart the PC for Anti-cheat mode"));
        assert_eq!(look(Status::SteppedAside), (false, "Wirefork — Stepped aside after an error"));
        assert_eq!(look(Status::Starting), (false, "Wirefork — Starting…"));
    }

    #[test]
    fn icon_is_32x32_rgba() {
        assert_eq!(icon_rgba_for(true).len(), 32 * 32 * 4);
        assert_eq!(icon_rgba_for(false).len(), 32 * 32 * 4);
    }

    #[test]
    fn active_icon_is_coloured() {
        let px = icon_rgba_for(true);
        assert_eq!(px[..4], [0x1e, 0x88, 0xe5, 0xff]);
        assert_eq!(px[px.len() - 4..], [0xfb, 0x8c, 0x00, 0xff]);
    }

    #[test]
    fn inactive_icon_is_greyscale() {
        let (on, off) = (icon_rgba_for(true), icon_rgba_for(false));
        let (on, off) = (on.as_chunks::<4>().0, off.as_chunks::<4>().0);
        assert!(off.iter().all(|p| p[0] == p[1] && p[1] == p[2]));
        // The same shape: two halves that can be told apart, as opaque.
        let (first, last) = (off[0], off[off.len() - 1]);
        assert!(first[0].abs_diff(last[0]) >= 24, "{first:?} {last:?}");
        for (a, b) in on.iter().zip(off) {
            assert_eq!(*b, if *a == on[0] { first } else { last });
            assert_eq!(a[3], b[3]);
        }
    }
}
