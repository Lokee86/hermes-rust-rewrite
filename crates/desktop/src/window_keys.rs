//! Per-window close-tab routing. Ported from upstream window-accelerator.ts
//! (#105498) and close-request-route.ts: a ⌘W/Ctrl+W close chord belongs to the
//! window it was typed in, a HUD window leaves HUD mode instead of closing a tab
//! in the hidden app window, and a chord that auto-repeats or arrives right as
//! focus lands is swallowed so it cannot act on the focused window.
use iced::window;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Focus and key events share one subscription to preserve their order.
#[derive(Clone)]
pub(super) enum Input {
    Focus(bool),
    Read,
    Viewport,
    Key(iced::keyboard::Event, iced::event::Status),
}

/// How long after a window gains focus its close chord is treated as belonging
/// to the app that just lost focus.
pub(super) const FOCUS_GRACE: Duration = Duration::from_millis(200);

/// When each window last gained focus. A window never seen focusing is outside
/// every grace period.
#[derive(Debug, Default)]
pub(super) struct FocusClock {
    focused_at: HashMap<window::Id, Instant>,
}

impl FocusClock {
    pub(super) fn note_focus(&mut self, window: window::Id, now: Instant) {
        self.focused_at.insert(window, now);
    }

    pub(super) fn since_focus(&self, window: window::Id, now: Instant) -> Option<Duration> {
        self.focused_at
            .get(&window)
            .map(|at| now.saturating_duration_since(*at))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseKey {
    CloseTab,
    LeaveHud,
    Swallow,
}

/// Decide what a platform-exact close chord typed in a window does. Auto-repeats
/// and chords within the activation grace are claimed but never act, and a HUD
/// window leaves HUD mode through its own close path.
pub(super) fn close_key_action(
    in_hud: bool,
    repeated: bool,
    since_focus: Option<Duration>,
) -> CloseKey {
    if repeated || since_focus.is_some_and(|elapsed| elapsed < FOCUS_GRACE) {
        return CloseKey::Swallow;
    }
    if in_hud {
        return CloseKey::LeaveHud;
    }
    CloseKey::CloseTab
}

/// Keyboard events from Quick Entry, the pet and the wake pill never reach the app's main
/// window shortcuts; Quick Entry keeps only its own close chord.
pub(super) fn floating_window_owns_input(
    window: window::Id,
    quick_entry: Option<window::Id>,
    pet: Option<window::Id>,
    wake: Option<window::Id>,
) -> bool {
    quick_entry == Some(window) || pet == Some(window) || wake == Some(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_clock_tracks_each_window_separately() {
        let start = Instant::now();
        let mut clock = FocusClock::default();
        let (a, b) = (window::Id::unique(), window::Id::unique());
        clock.note_focus(a, start);
        clock.note_focus(b, start + Duration::from_millis(150));
        let now = start + Duration::from_millis(210);
        assert_eq!(clock.since_focus(a, now), Some(Duration::from_millis(210)));
        assert_eq!(clock.since_focus(b, now), Some(Duration::from_millis(60)));
        assert_eq!(clock.since_focus(window::Id::unique(), now), None);
    }

    #[test]
    fn close_chords_inside_the_activation_grace_or_auto_repeat_are_swallowed() {
        assert_eq!(close_key_action(false, false, None), CloseKey::CloseTab);
        assert_eq!(
            close_key_action(false, false, Some(Duration::from_millis(199))),
            CloseKey::Swallow
        );
        assert_eq!(
            close_key_action(false, false, Some(Duration::from_millis(200))),
            CloseKey::CloseTab
        );
        assert_eq!(close_key_action(false, true, None), CloseKey::Swallow);
        assert_eq!(
            close_key_action(true, true, None),
            CloseKey::Swallow,
            "a repeat never reaches the HUD close path either"
        );
    }

    #[test]
    fn a_close_chord_in_the_hud_leaves_hud_mode() {
        assert_eq!(close_key_action(true, false, None), CloseKey::LeaveHud);
        assert_eq!(
            close_key_action(true, false, Some(Duration::from_millis(500))),
            CloseKey::LeaveHud
        );
        assert_eq!(
            close_key_action(true, false, Some(Duration::from_millis(50))),
            CloseKey::Swallow,
            "a chord landing as the HUD gains focus belongs to the previous app"
        );
    }

    #[test]
    fn floating_windows_keep_their_keys_away_from_main_shortcuts() {
        let (main, hud, quick, pet, wake) = (
            window::Id::unique(), window::Id::unique(), window::Id::unique(),
            window::Id::unique(), window::Id::unique(),
        );
        for (name, window) in [("quick", quick), ("pet", pet), ("wake", wake)] {
            assert!(floating_window_owns_input(window, Some(quick), Some(pet), Some(wake)), "{name}");
        }
        for (name, window) in [("main", main), ("hud", hud)] {
            assert!(!floating_window_owns_input(window, Some(quick), Some(pet), Some(wake)), "{name}");
        }
        assert!(!floating_window_owns_input(quick, None, Some(pet), Some(wake)), "quick closed");
        assert!(!floating_window_owns_input(pet, Some(quick), None, Some(wake)), "pet closed");
        assert!(!floating_window_owns_input(wake, Some(quick), Some(pet), None), "wake closed");
    }
}
