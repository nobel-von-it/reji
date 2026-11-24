//! Pure business logic for input engines (EN, RU, JP).
//!
//! This crate has no Wayland dependencies.

/// State of the input engine finite state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineState {
    #[default]
    Idle,
    Composing,
    Selecting,
}

/// Common trait implemented by all language engines.
pub trait InputEngine: Send {
    fn state(&self) -> EngineState;
    fn reset(&mut self);
}

/// English pass-through engine: never composes, just reports idle.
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
}

impl EnglishEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_engine_starts_idle() {
        let e = EnglishEngine::new();
        assert_eq!(e.state(), EngineState::Idle);
    }
}
