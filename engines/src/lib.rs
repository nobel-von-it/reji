//! Pure business logic for input engines (EN, RU, JP).
//!
//! This crate has no Wayland dependencies.
//!
//! EN and RU never compose text: EN forwards every key to the virtual
//! keyboard, RU commits printable characters straight to the text input.
//! Preedit and candidate selection are reserved for the future JP (Mozc)
//! engine.

/// State of the input engine finite state machine.
///
/// `Composing` and `Selecting` are used by the JP engine only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineState {
    #[default]
    Idle,
    Composing,
    Selecting,
}

/// Snapshot of modifier state for a key event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub super_key: bool,
    pub shift: bool,
}

/// A key event delivered to an engine.
#[derive(Debug, Clone)]
pub struct KeyEvent {
    pub pressed: bool,
    pub keycode: u32,
    pub keysym: u32,
    pub utf8: String,
    pub modifiers: Modifiers,
}

/// Action an engine wants the frontend to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineAction {
    /// Commit the given text directly (RU printable characters, JP candidates).
    Commit(String),
    /// Commit text, then forward the originating key to the window (JP).
    CommitAndForward(String),
    /// Update the preedit string (text, cursor_begin, cursor_end). JP only.
    SetPreedit {
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    /// Forward the key event to the active window untouched.
    PassThrough,
    /// Consume the event (do nothing).
    Consume,
}

/// Common trait implemented by all language engines.
pub trait InputEngine: Send {
    fn state(&self) -> EngineState;
    fn reset(&mut self);
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction;
}

/// Language identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    En,
    Ru,
    Jp,
}

impl Language {
    pub fn as_str(&self) -> &'static str {
        match self {
            Language::En => "en",
            Language::Ru => "ru",
            Language::Jp => "jp",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "en" | "english" => Some(Language::En),
            "ru" | "russian" => Some(Language::Ru),
            "jp" | "ja" | "japanese" => Some(Language::Jp),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        // Only working languages participate in the switch cycle; JP is a
        // placeholder for a future sprint and is not reachable via switch.
        match self {
            Language::En => Language::Ru,
            Language::Ru => Language::En,
            Language::Jp => Language::En,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A printable character sequence from an xkb state: letters, digits,
/// punctuation, symbols and space are all text; control characters and an
/// empty string (arrows and other non-printing keysyms) are not.
fn is_printable(utf8: &str) -> bool {
    !utf8.is_empty() && !utf8.chars().any(char::is_control)
}

/// JP placeholder: a separator commits the buffered reading.
fn is_separator(c: char) -> bool {
    c.is_whitespace() || c.is_ascii_punctuation()
}

// ---------------------------------------------------------------------------
// EN engine: every key goes to the virtual keyboard
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct EnglishEngine;

impl EnglishEngine {
    pub fn new() -> Self {
        Self
    }
}

impl InputEngine for EnglishEngine {
    fn state(&self) -> EngineState {
        EngineState::Idle
    }

    fn reset(&mut self) {}

    fn handle_key(&mut self, _event: KeyEvent) -> EngineAction {
        EngineAction::PassThrough
    }
}

// ---------------------------------------------------------------------------
// RU engine: printable text is committed, everything else is forwarded
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct RussianEngine;

impl RussianEngine {
    pub fn new() -> Self {
        Self
    }
}

impl InputEngine for RussianEngine {
    fn state(&self) -> EngineState {
        EngineState::Idle
    }

    fn reset(&mut self) {}

    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        // The frontend bypasses Ctrl/Alt/Super before the engine; keep the
        // guard here too so no caller can accidentally commit a hotkey.
        if event.modifiers.ctrl || event.modifiers.alt || event.modifiers.super_key {
            return EngineAction::PassThrough;
        }

        if !event.pressed {
            // A printable press was committed, so the virtual keyboard never
            // saw it. Its release must not produce a key-up without key-down.
            return if is_printable(&event.utf8) {
                EngineAction::Consume
            } else {
                EngineAction::PassThrough
            };
        }

        if is_printable(&event.utf8) {
            EngineAction::Commit(event.utf8)
        } else {
            EngineAction::PassThrough
        }
    }
}

// ---------------------------------------------------------------------------
// JP engine (placeholder for Mozc): the only consumer of preedit
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct JapaneseEngine {
    state: EngineState,
    preedit: String,
}

impl InputEngine for JapaneseEngine {
    fn state(&self) -> EngineState {
        self.state
    }

    fn reset(&mut self) {
        self.state = EngineState::Idle;
        self.preedit.clear();
    }

    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        if !event.pressed {
            return if event.utf8.is_empty() {
                EngineAction::PassThrough
            } else {
                EngineAction::Consume
            };
        }
        if event.utf8.is_empty() {
            return EngineAction::PassThrough;
        }

        let utf8 = event.utf8;
        if utf8.chars().any(char::is_control) {
            if !self.preedit.is_empty() {
                let word = std::mem::take(&mut self.preedit);
                self.state = EngineState::Idle;
                return EngineAction::CommitAndForward(word);
            }
            return EngineAction::PassThrough;
        }

        if utf8.chars().next().is_some_and(is_separator) {
            if !self.preedit.is_empty() {
                let word = std::mem::take(&mut self.preedit);
                self.state = EngineState::Idle;
                return EngineAction::Commit(format!("{word}{utf8}"));
            }
            return EngineAction::PassThrough;
        }

        self.preedit.push_str(&utf8);
        self.state = EngineState::Composing;
        let cursor = self.preedit.len() as i32;
        EngineAction::SetPreedit {
            text: self.preedit.clone(),
            cursor_begin: cursor,
            cursor_end: cursor,
        }
    }
}

impl JapaneseEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn make_engine(lang: Language) -> Box<dyn InputEngine> {
    match lang {
        Language::En => Box::new(EnglishEngine),
        Language::Ru => Box::new(RussianEngine),
        Language::Jp => Box::new(JapaneseEngine::new()),
    }
}

pub type EnEngine = EnglishEngine;
pub type RuEngine = RussianEngine;
pub type JpEngine = JapaneseEngine;

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(pressed: bool, utf8: &str) -> KeyEvent {
        KeyEvent {
            pressed,
            keycode: 30,
            keysym: 0,
            utf8: utf8.to_string(),
            modifiers: Modifiers::default(),
        }
    }

    fn ev_with_mods(pressed: bool, utf8: &str, modifiers: Modifiers) -> KeyEvent {
        KeyEvent {
            modifiers,
            ..ev(pressed, utf8)
        }
    }

    #[test]
    fn english_forwards_all_keys_in_both_directions() {
        let mut en = EnglishEngine::new();
        for utf8 in [
            "a", "7", ",", "№", " ", "\r", "\n", "\t", "\x08", "\x1b", "",
        ] {
            for pressed in [true, false] {
                assert_eq!(
                    en.handle_key(ev(pressed, utf8)),
                    EngineAction::PassThrough,
                    "EN must not intercept {utf8:?} (pressed={pressed})"
                );
            }
        }
        assert_eq!(en.state(), EngineState::Idle);
    }

    #[test]
    fn english_ignores_modifiers_and_never_commits_or_composes() {
        let mut en = EnglishEngine::new();
        for (name, modifiers) in [
            (
                "ctrl",
                Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
            ),
            (
                "alt",
                Modifiers {
                    alt: true,
                    ..Modifiers::default()
                },
            ),
            (
                "super",
                Modifiers {
                    super_key: true,
                    ..Modifiers::default()
                },
            ),
            (
                "shift",
                Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            ),
        ] {
            assert_eq!(
                en.handle_key(ev_with_mods(true, "A", modifiers)),
                EngineAction::PassThrough,
                "EN modified by {name} must still pass through"
            );
        }
        assert_eq!(en.state(), EngineState::Idle);
    }

    #[test]
    fn english_typing_sequence_produces_no_preedit() {
        // A separate tester would type a whole word plus separators and check
        // that no composing state or commit is ever produced.
        let mut en = EnglishEngine::new();
        for ch in "heloo ".chars() {
            assert_eq!(
                en.handle_key(ev(true, &ch.to_string())),
                EngineAction::PassThrough
            );
        }
        assert_eq!(en.handle_key(ev(true, "\x1b")), EngineAction::PassThrough);
        assert_eq!(en.state(), EngineState::Idle);
    }

    #[test]
    fn russian_commits_every_printable_character_verbatim() {
        let mut ru = RussianEngine::new();
        // Letters, digits, punctuation, symbols, space and non-ASCII text.
        for text in [
            "п", "Я", "7", "0", ".", ",", "?", "!", ":", ";", "№", " ", "é", "あ",
        ] {
            assert_eq!(
                ru.handle_key(ev(true, text)),
                EngineAction::Commit(text.to_string()),
                "RU printable {text:?} must be committed as-is"
            );
            assert_eq!(ru.state(), EngineState::Idle);
        }
    }

    #[test]
    fn russian_forwards_control_keys_and_non_printing_keys() {
        let mut ru = RussianEngine::new();
        // Enter, Backspace, Tab and Esc arrive as control characters;
        // arrows and other non-printing keysyms arrive as an empty string.
        for utf8 in ["\r", "\n", "\x08", "\t", "\x1b", ""] {
            assert_eq!(
                ru.handle_key(ev(true, utf8)),
                EngineAction::PassThrough,
                "RU control key {utf8:?} must be forwarded to the window"
            );
            assert_eq!(
                ru.handle_key(ev(false, utf8)),
                EngineAction::PassThrough,
                "RU control release {utf8:?} must be forwarded to the window"
            );
        }
    }

    #[test]
    fn russian_consumes_release_of_a_printable_key() {
        let mut ru = RussianEngine::new();
        assert_eq!(
            ru.handle_key(ev(true, "ф")),
            EngineAction::Commit("ф".into())
        );
        // There was no matching virtual-key down for this key, so a key-up
        // must not be emitted either.
        assert_eq!(ru.handle_key(ev(false, "ф")), EngineAction::Consume);
    }

    #[test]
    fn russian_never_accumulates_a_word() {
        // Two consecutive letters must be two independent commits: no buffers,
        // no corrections, no implicit separator handling.
        let mut ru = RussianEngine::new();
        assert_eq!(
            ru.handle_key(ev(true, "п")),
            EngineAction::Commit("п".into())
        );
        assert_eq!(
            ru.handle_key(ev(true, "р")),
            EngineAction::Commit("р".into())
        );
        assert_eq!(
            ru.handle_key(ev(true, "и")),
            EngineAction::Commit("и".into())
        );
        assert_eq!(
            ru.handle_key(ev(true, "в")),
            EngineAction::Commit("в".into())
        );
        assert_eq!(
            ru.handle_key(ev(true, "е")),
            EngineAction::Commit("е".into())
        );
        assert_eq!(
            ru.handle_key(ev(true, "т")),
            EngineAction::Commit("т".into())
        );
        assert_eq!(ru.state(), EngineState::Idle);
    }

    #[test]
    fn russian_forwards_ctrl_alt_super_combinations() {
        let mut ru = RussianEngine::new();
        for modifiers in [
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
        ] {
            assert_eq!(
                ru.handle_key(ev_with_mods(true, "ф", modifiers)),
                EngineAction::PassThrough,
                "RU hotkey must not be committed"
            );
            assert_eq!(
                ru.handle_key(ev_with_mods(false, "ф", modifiers)),
                EngineAction::PassThrough,
                "RU hotkey release must be forwarded"
            );
        }
    }

    #[test]
    fn russian_shift_still_commits_uppercase_text() {
        let mut ru = RussianEngine::new();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            ru.handle_key(ev_with_mods(true, "Ф", shift)),
            EngineAction::Commit("Ф".into())
        );
    }

    #[test]
    fn japanese_still_buffers_preedit() {
        let mut jp = JapaneseEngine::new();
        assert_eq!(jp.state(), EngineState::Idle);
        assert_eq!(
            jp.handle_key(ev(true, "あ")),
            EngineAction::SetPreedit {
                text: "あ".into(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
        assert_eq!(jp.state(), EngineState::Composing);
        assert_eq!(
            jp.handle_key(ev(true, "い")),
            EngineAction::SetPreedit {
                text: "あい".into(),
                cursor_begin: 6,
                cursor_end: 6,
            }
        );
    }

    #[test]
    fn japanese_commits_buffered_text_on_separator_and_control_key() {
        let mut jp = JapaneseEngine::new();
        jp.handle_key(ev(true, "あ"));
        assert_eq!(
            jp.handle_key(ev(true, " ")),
            EngineAction::Commit("あ ".into())
        );
        assert_eq!(jp.state(), EngineState::Idle);

        jp.handle_key(ev(true, "い"));
        assert_eq!(
            jp.handle_key(ev(true, "\r")),
            EngineAction::CommitAndForward("い".into())
        );
        assert_eq!(jp.state(), EngineState::Idle);
    }

    #[test]
    fn japanese_reset_clears_preedit() {
        let mut jp = JapaneseEngine::new();
        jp.handle_key(ev(true, "あ"));
        jp.reset();
        assert_eq!(jp.state(), EngineState::Idle);
        assert_eq!(
            jp.handle_key(ev(true, "い")),
            EngineAction::SetPreedit {
                text: "い".into(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
    }

    #[test]
    fn make_engine_wires_the_expected_behaviour() {
        let en = make_engine(Language::En);
        assert_eq!(en.state(), EngineState::Idle);
        let ru = make_engine(Language::Ru);
        assert_eq!(ru.state(), EngineState::Idle);
        let jp = make_engine(Language::Jp);
        assert_eq!(jp.state(), EngineState::Idle);

        let mut en = make_engine(Language::En);
        let mut ru = make_engine(Language::Ru);
        let mut jp = make_engine(Language::Jp);
        assert_eq!(en.handle_key(ev(true, "a")), EngineAction::PassThrough);
        assert_eq!(
            ru.handle_key(ev(true, "а")),
            EngineAction::Commit("а".into())
        );
        assert!(matches!(
            jp.handle_key(ev(true, "あ")),
            EngineAction::SetPreedit { .. }
        ));
    }

    #[test]
    fn language_cycle_excludes_jp() {
        assert_eq!(Language::En.next(), Language::Ru);
        assert_eq!(Language::Ru.next(), Language::En);
        assert_eq!(Language::Jp.next(), Language::En);
        assert_eq!(Language::parse("ru"), Some(Language::Ru));
    }
}
