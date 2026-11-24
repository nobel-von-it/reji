//! Pure business logic for input engines (EN, RU, JP).
//!
//! This crate has no Wayland dependencies.

use tracing::debug;

/// State of the input engine finite state machine.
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
    /// Commit the given text directly.
    Commit(String),
    /// Update the preedit string (text, cursor_begin, cursor_end).
    SetPreedit {
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    /// Forward the key event to the active window untouched.
    Forward,
    /// Consume the event (do nothing).
    Consume,
}

/// Common trait implemented by all language engines.
pub trait InputEngine: Send {
    fn state(&self) -> EngineState;
    fn reset(&mut self);
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction;

    // Convenience aliases for alternative naming used by callers.
    fn process_key(&mut self, event: KeyEvent) -> EngineAction {
        self.handle_key(event)
    }
    fn on_key(&mut self, event: KeyEvent) -> EngineAction {
        self.handle_key(event)
    }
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
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "en" | "english" => Some(Language::En),
            "ru" | "russian" => Some(Language::Ru),
            "jp" | "ja" | "japanese" => Some(Language::Jp),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        match self {
            Language::En => Language::Ru,
            Language::Ru => Language::Jp,
            Language::Jp => Language::En,
        }
    }
}

/// English pass-through engine: commits printable characters directly.
#[derive(Debug, Default)]
pub struct EnglishEngine {
    state: EngineState,
}

impl InputEngine for EnglishEngine {
    fn state(&self) -> EngineState {
        self.state
    }
    fn reset(&mut self) {
        self.state = EngineState::Idle;
    }
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        if !event.pressed {
            // Release of a printable key we committed: consume to avoid stray events.
            if !event.utf8.is_empty() {
                return EngineAction::Consume;
            }
            return EngineAction::Forward;
        }
        if event.utf8.is_empty() {
            debug!("english: no utf8, forwarding");
            EngineAction::Forward
        } else {
            EngineAction::Commit(event.utf8)
        }
    }
}

impl EnglishEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Russian engine: commits printable characters directly (Russian layout).
#[derive(Debug, Default)]
pub struct RussianEngine {
    state: EngineState,
}

impl InputEngine for RussianEngine {
    fn state(&self) -> EngineState {
        self.state
    }
    fn reset(&mut self) {
        self.state = EngineState::Idle;
    }
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        if !event.pressed {
            if !event.utf8.is_empty() {
                return EngineAction::Consume;
            }
            return EngineAction::Forward;
        }
        if event.utf8.is_empty() {
            debug!("russian: no utf8, forwarding");
            EngineAction::Forward
        } else {
            EngineAction::Commit(event.utf8)
        }
    }
}

impl RussianEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Japanese engine placeholder (Mozc wrapper) for Sprint 2: acts as direct commit
/// for ASCII, composition handled in later sprints.
#[derive(Debug, Default)]
pub struct JapaneseEngine {
    state: EngineState,
}

impl InputEngine for JapaneseEngine {
    fn state(&self) -> EngineState {
        self.state
    }
    fn reset(&mut self) {
        self.state = EngineState::Idle;
    }
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        if !event.pressed {
            if !event.utf8.is_empty() {
                return EngineAction::Consume;
            }
            return EngineAction::Forward;
        }
        if event.utf8.is_empty() {
            EngineAction::Forward
        } else {
            EngineAction::Commit(event.utf8)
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
        Language::En => Box::new(EnglishEngine::new()),
        Language::Ru => Box::new(RussianEngine::new()),
        Language::Jp => Box::new(JapaneseEngine::new()),
    }
}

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

    #[test]
    fn english_starts_idle() {
        let e = EnglishEngine::new();
        assert_eq!(e.state(), EngineState::Idle);
    }

    #[test]
    fn english_commits_printable() {
        let mut e = EnglishEngine::new();
        assert_eq!(
            e.handle_key(ev(true, "a")),
            EngineAction::Commit("a".into())
        );
    }

    #[test]
    fn english_forwards_empty() {
        let mut e = EnglishEngine::new();
        assert_eq!(e.handle_key(ev(true, "")), EngineAction::Forward);
    }

    #[test]
    fn english_release_printable_consumed() {
        let mut e = EnglishEngine::new();
        assert_eq!(e.handle_key(ev(false, "a")), EngineAction::Consume);
    }

    #[test]
    fn english_release_nav_forwarded() {
        let mut e = EnglishEngine::new();
        assert_eq!(e.handle_key(ev(false, "")), EngineAction::Forward);
    }

    #[test]
    fn russian_commits_cyrillic() {
        let mut e = RussianEngine::new();
        assert_eq!(
            e.handle_key(ev(true, "п")),
            EngineAction::Commit("п".into())
        );
    }

    #[test]
    fn language_cycle() {
        assert_eq!(Language::En.next(), Language::Ru);
        assert_eq!(Language::Ru.next(), Language::Jp);
        assert_eq!(Language::Jp.next(), Language::En);
    }

    #[test]
    fn language_parse() {
        assert_eq!(Language::from_str("ru"), Some(Language::Ru));
        assert_eq!(Language::from_str("EN"), Some(Language::En));
        assert_eq!(Language::from_str("nope"), None);
    }
}

/// Type aliases for shorter engine names.
pub type EnEngine = EnglishEngine;
pub type RuEngine = RussianEngine;
pub type JpEngine = JapaneseEngine;
