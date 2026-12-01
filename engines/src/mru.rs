//! MRU (most-recently-used) language switching.
//!
//! `mru_order[0]` is the language most recently used for typing; `cycle_pos`
//! walks through the list during one rapid series of `switch` commands. Typing
//! (or a pause between switches) promotes the selected language to the head of
//! the list, so the next series starts from the two languages actually used.

use super::{Language, is_printable};
use std::time::{Duration, Instant};

/// Switches spaced farther apart than this start a new series.
pub const SWITCH_SERIES_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone)]
pub struct MruSwitcher {
    order: Vec<Language>,
    cycle_pos: usize,
    last_switch_at: Option<Instant>,
    timeout: Duration,
}

impl Default for MruSwitcher {
    fn default() -> Self {
        Self::new()
    }
}

impl MruSwitcher {
    pub fn new() -> Self {
        Self::with_timeout(SWITCH_SERIES_TIMEOUT)
    }

    /// Mainly useful for tests that want a shorter or longer series window.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            order: vec![Language::En, Language::Ru, Language::Jp],
            cycle_pos: 0,
            last_switch_at: None,
            timeout,
        }
    }

    pub fn current(&self) -> Language {
        self.order[self.cycle_pos]
    }

    pub fn order(&self) -> &[Language] {
        &self.order
    }

    pub fn cycle_pos(&self) -> usize {
        self.cycle_pos
    }

    pub fn last_switch_at(&self) -> Option<Instant> {
        self.last_switch_at
    }

    /// Handle an external `switch` command at `now` and return the new active
    /// language.
    ///
    /// A new series (pause or key press since the last switch) first fixes the
    /// previous choice, then selects the runner-up. Within a series the
    /// position simply advances through the MRU list.
    pub fn handle_switch(&mut self, now: Instant) -> Language {
        let series_ended = match self.last_switch_at {
            None => true,
            Some(last) => now.checked_duration_since(last).unwrap_or(Duration::ZERO) > self.timeout,
        };

        if series_ended {
            if self.cycle_pos != 0 {
                self.commit_mru();
            }
            // The runner-up is always at index 1 after a commit.
            self.cycle_pos = 1;
        } else {
            self.cycle_pos = (self.cycle_pos + 1) % self.order.len();
        }

        self.last_switch_at = Some(now);
        self.current()
    }

    /// A physical key press: any key ends a rapid-switch series, but only
    /// printable text fixes the active language as the most recently used.
    /// Control keys (Enter, Backspace, arrows, hotkeys) pass an empty string.
    pub fn note_key_press(&mut self, utf8: &str) {
        self.last_switch_at = None;
        if is_printable(utf8) {
            self.commit_mru();
        }
    }

    /// Select a language directly. With `promote` it becomes the head of the
    /// MRU list (`reji set`); otherwise only `cycle_pos` moves, leaving the
    /// MRU order untouched (temporary password-field override and its undo).
    /// Either way the current switch series is closed.
    pub fn select(&mut self, lang: Language, promote: bool) {
        let Some(pos) = self.order.iter().position(|&item| item == lang) else {
            return;
        };
        if promote {
            self.order.remove(pos);
            self.order.insert(0, lang);
            self.cycle_pos = 0;
        } else {
            self.cycle_pos = pos;
        }
        self.last_switch_at = None;
    }

    /// Move the active language to the head of the MRU list and close the
    /// current series.
    pub fn commit_mru(&mut self) {
        if self.order.is_empty() {
            return;
        }
        let pos = self.cycle_pos.min(self.order.len() - 1);
        let lang = self.order.remove(pos);
        self.order.insert(0, lang);
        self.cycle_pos = 0;
        self.last_switch_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(s: &MruSwitcher) -> Vec<Language> {
        s.order().to_vec()
    }

    #[test]
    fn starts_in_english_with_en_ru_jp_order() {
        let s = MruSwitcher::new();
        assert_eq!(s.current(), Language::En);
        assert_eq!(order(&s), vec![Language::En, Language::Ru, Language::Jp]);
        assert_eq!(s.cycle_pos(), 0);
        assert_eq!(s.last_switch_at(), None);
        assert_eq!(SWITCH_SERIES_TIMEOUT, Duration::from_millis(1200));
    }

    #[test]
    fn typing_alternates_ru_and_en_and_never_promotes_jp() {
        // Independent tester: only RU and EN are ever typed, so JP must stay
        // at the tail no matter how many switches happen in between.
        let mut s = MruSwitcher::new();
        let mut now = Instant::now();
        assert_eq!(s.current(), Language::En);

        for expected in [
            Language::Ru,
            Language::En,
            Language::Ru,
            Language::En,
            Language::Ru,
        ] {
            now += Duration::from_secs(2); // separate series each time
            assert_eq!(s.handle_switch(now), expected);
            assert_eq!(s.current(), expected);

            s.note_key_press("а"); // printable text in either language
            assert_eq!(s.current(), expected, "typing must not change language");
            assert_eq!(s.cycle_pos(), 0, "typing must close the series");
            assert_eq!(s.order()[2], Language::Jp, "JP must not be promoted");
        }

        assert_eq!(order(&s), vec![Language::Ru, Language::En, Language::Jp]);
    }

    #[test]
    fn double_click_selects_jp_and_typing_makes_a_toggle_with_previous() {
        // EN -> (switch) RU -> (fast switch) JP -> type -> single switches
        // must now alternate JP with EN, the last language actually typed.
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();

        assert_eq!(s.handle_switch(t0), Language::Ru);
        assert_eq!(
            s.handle_switch(t0 + Duration::from_millis(250)),
            Language::Jp
        );
        assert_eq!(s.current(), Language::Jp);
        // Nothing typed yet: JP is merely visited, not promoted.
        assert_eq!(order(&s), vec![Language::En, Language::Ru, Language::Jp]);

        s.note_key_press("あ");
        assert_eq!(s.current(), Language::Jp);
        assert_eq!(order(&s), vec![Language::Jp, Language::En, Language::Ru]);

        let after_typing = t0 + Duration::from_secs(5);
        assert_eq!(s.handle_switch(after_typing), Language::En);
        s.note_key_press("a");
        assert_eq!(order(&s), vec![Language::En, Language::Jp, Language::Ru]);

        assert_eq!(
            s.handle_switch(after_typing + Duration::from_secs(5)),
            Language::Jp
        );
        s.note_key_press("あ");
        assert_eq!(
            s.handle_switch(after_typing + Duration::from_secs(10)),
            Language::En
        );
    }

    #[test]
    fn pause_commits_previous_choice_before_starting_a_new_series() {
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        assert_eq!(s.handle_switch(t0), Language::Ru);
        assert_eq!(
            s.handle_switch(t0 + Duration::from_millis(100)),
            Language::Jp
        );

        // No typing; a long pause still fixes JP before the next switch.
        assert_eq!(s.handle_switch(t0 + Duration::from_secs(3)), Language::En);
        assert_eq!(order(&s), vec![Language::Jp, Language::En, Language::Ru]);
        assert_eq!(s.cycle_pos(), 1);
    }

    #[test]
    fn rapid_switches_cycle_through_all_three_languages() {
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        for (offset, expected) in [
            (0, Language::Ru),
            (100, Language::Jp),
            (200, Language::En),
            (300, Language::Ru),
        ] {
            assert_eq!(
                s.handle_switch(t0 + Duration::from_millis(offset)),
                expected,
                "switch after {offset} ms"
            );
        }
        // Cycling alone never changes the MRU order.
        assert_eq!(order(&s), vec![Language::En, Language::Ru, Language::Jp]);
    }

    #[test]
    fn control_key_ends_series_but_does_not_promote_language() {
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        assert_eq!(s.handle_switch(t0), Language::Ru);
        assert_eq!(
            s.handle_switch(t0 + Duration::from_millis(100)),
            Language::Jp
        );

        s.note_key_press(""); // Backspace / Enter / hotkey
        assert_eq!(s.order(), &[Language::En, Language::Ru, Language::Jp]);
        assert_eq!(s.cycle_pos(), 2);
        assert_eq!(s.last_switch_at(), None);

        // The following switch fixes JP even though it arrives immediately.
        assert_eq!(
            s.handle_switch(t0 + Duration::from_millis(200)),
            Language::En
        );
        assert_eq!(order(&s), vec![Language::Jp, Language::En, Language::Ru]);
    }

    #[test]
    fn boundary_of_the_series_timeout_is_strict() {
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        assert_eq!(s.handle_switch(t0), Language::Ru);

        // Exactly 1200 ms still belongs to the ongoing series.
        assert_eq!(s.handle_switch(t0 + SWITCH_SERIES_TIMEOUT), Language::Jp);
        assert_eq!(order(&s), vec![Language::En, Language::Ru, Language::Jp]);

        // The timestamp moved to the last switch, so a further full timeout
        // plus one millisecond is needed to end this series.
        let later = t0 + SWITCH_SERIES_TIMEOUT + SWITCH_SERIES_TIMEOUT + Duration::from_millis(1);
        assert_eq!(s.handle_switch(later), Language::En);
        assert_eq!(order(&s), vec![Language::Jp, Language::En, Language::Ru]);
    }

    #[test]
    fn select_promotes_only_when_requested() {
        // Independent tester: `set` must put the language at index 0, while
        // a temporary override only moves the cursor without reordering.
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        s.handle_switch(t0); // RU, still [EN, RU, JP]

        s.select(Language::Jp, true);
        assert_eq!(s.current(), Language::Jp);
        assert_eq!(s.order(), &[Language::Jp, Language::En, Language::Ru]);
        assert_eq!(s.cycle_pos(), 0, "set must reset the cycle position");
        assert_eq!(s.last_switch_at(), None, "set must end the series");

        let promoted = order(&s);
        s.select(Language::En, false);
        assert_eq!(s.current(), Language::En);
        assert_eq!(s.order(), promoted, "temporary override must not reorder");
        assert_eq!(s.cycle_pos(), 1);

        s.select(Language::Ru, false);
        assert_eq!(s.current(), Language::Ru);
        assert_eq!(s.order(), promoted);
        assert_eq!(s.cycle_pos(), 2);
        assert_eq!(s.last_switch_at(), None);
    }

    #[test]
    fn commit_mru_is_idempotent() {
        let mut s = MruSwitcher::new();
        let t0 = Instant::now();
        s.handle_switch(t0); // RU
        s.handle_switch(t0 + Duration::from_millis(100)); // JP
        s.commit_mru();
        let committed = order(&s);
        for _ in 0..3 {
            s.commit_mru();
            assert_eq!(order(&s), committed);
            assert_eq!(s.cycle_pos(), 0);
        }
    }
}
