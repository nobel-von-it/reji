//! Pure business logic for input engines (EN, RU, JP).
//!
//! This crate has no Wayland dependencies.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use tracing::info;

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
    /// Commit text, then forward the originating key to the window.
    CommitAndForward(String),
    /// Update the preedit string (text, cursor_begin, cursor_end).
    SetPreedit {
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    /// Forward the key event to the active window untouched.
    Forward,
    /// Alias for Forward.
    PassThrough,
    /// Consume the event (do nothing).
    Consume,
}

/// Common trait implemented by all language engines.
pub trait InputEngine: Send {
    fn state(&self) -> EngineState;
    fn reset(&mut self);
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction;

    fn set_direct_mode(&mut self, _direct: bool) {}
    fn flush_preedit(&mut self) -> EngineAction {
        EngineAction::Consume
    }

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
// SymSpell (minimal)
// ---------------------------------------------------------------------------

const MAX_EDIT_DISTANCE: usize = 2;

/// Built-in frequency dictionaries (word count per line), taken from
/// hermitdave/FrequencyWords 2018: en_50k.txt and ru_50k.txt.
pub const EN_DICT: &str = include_str!("dicts/en.txt");
pub const RU_DICT: &str = include_str!("dicts/ru.txt");

fn load_builtin(dict: &str) -> SymSpell {
    let mut s = SymSpell::new();
    for line in dict.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(word), Some(count)) = (parts.next(), parts.next().and_then(|c| c.parse::<u64>().ok())) {
            s.add_word(word, count);
        }
    }
    s
}

// Dictionaries are built once and shared by all engine instances. Loading 50k
// words four times (two logs + two engines) would waste startup time and RAM.
static EN_SYMSPELL: OnceLock<SymSpell> = OnceLock::new();
static RU_SYMSPELL: OnceLock<SymSpell> = OnceLock::new();

fn en_symspell() -> &'static SymSpell {
    EN_SYMSPELL.get_or_init(|| load_builtin(EN_DICT))
}

fn ru_symspell() -> &'static SymSpell {
    RU_SYMSPELL.get_or_init(|| load_builtin(RU_DICT))
}

#[derive(Debug, Clone, Default)]
pub struct SymSpell {
    pub words: HashMap<String, u64>,
    // Words are stored once; the delete index keeps indices instead of
    // cloning each word into every bucket (50k words -> millions of buckets).
    word_list: Vec<String>,
    word_index: HashMap<String, u32>,
    deletes: HashMap<String, Vec<u32>>,
}

impl SymSpell {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_word(&mut self, word: &str, count: u64) {
        let w = word.to_lowercase();
        let entry = self.words.entry(w.clone()).or_insert(0);
        if count > *entry {
            *entry = count;
        }

        let idx = match self.word_index.get(&w).copied() {
            Some(idx) => idx,
            None => {
                let idx = self.word_list.len() as u32;
                self.word_list.push(w.clone());
                self.word_index.insert(w.clone(), idx);
                idx
            }
        };

        let mut variants = HashSet::new();
        Self::delete_variants(&w, MAX_EDIT_DISTANCE, &mut variants);
        for key in variants {
            self.deletes.entry(key).or_default().push(idx);
        }
    }

    pub fn load_words(&mut self, words: &[(&str, u64)]) {
        for (w, c) in words {
            self.add_word(w, *c);
        }
    }

    /// SymSpell deletion keys: remove at most `max` characters (never more),
    /// keeping only lengths >= 1. Generating all subsets recursively would
    /// explode the index and make loading a 50k dictionary take tens of seconds.
    fn delete_variants(word: &str, max: usize, result: &mut HashSet<String>) {
        let chars: Vec<char> = word.chars().collect();
        let n = chars.len();
        if max == 0 || n == 0 {
            return;
        }
        for i in 0..n {
            let mut one = String::with_capacity(word.len());
            for (pos, c) in chars.iter().enumerate() {
                if pos != i {
                    one.push(*c);
                }
            }
            result.insert(one.clone());
            if max > 1 && n > 2 {
                let one_chars: Vec<char> = one.chars().collect();
                for j in 0..one_chars.len() {
                    let mut two = String::with_capacity(one.len());
                    for (pos, c) in one_chars.iter().enumerate() {
                        if pos != j {
                            two.push(*c);
                        }
                    }
                    result.insert(two);
                }
            }
        }
    }

    pub fn lookup(&self, word: &str) -> Option<String> {
        if self.words.is_empty() {
            return None;
        }
        let w = word.to_lowercase();
        let orig_freq = self.words.get(&w).copied().unwrap_or(0);

        let mut variants = HashSet::new();
        Self::delete_variants(&w, MAX_EDIT_DISTANCE, &mut variants);

        // Highest frequency wins; ties go to the smaller edit distance.
        let mut best: Option<(u64, usize, &str)> = None;
        let mut seen: HashSet<u32> = HashSet::new();
        for key in variants {
            if let Some(indices) = self.deletes.get(&key) {
                for &idx in indices {
                    if !seen.insert(idx) {
                        continue;
                    }
                    let cand = self.word_list.get(idx as usize)?;
                    if cand == &w {
                        continue;
                    }
                    let freq = self.words.get(cand).copied().unwrap_or(0);
                    // A less frequent candidate can never beat the original.
                    if freq <= orig_freq {
                        continue;
                    }
                    let dist = edit_distance(&w, cand);
                    if dist > MAX_EDIT_DISTANCE {
                        continue;
                    }
                    let better = match best {
                        None => true,
                        Some((bf, bd, _)) => freq > bf || (freq == bf && dist < bd),
                    };
                    if better {
                        best = Some((freq, dist, cand));
                    }
                }
            }
        }

        best.map(|(_, _, cand)| cand.to_string())
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn is_separator(c: char) -> bool {
    c.is_whitespace() || c.is_ascii_punctuation()
}

fn is_snake_or_camel(w: &str) -> bool {
    if w.contains('_') {
        return true;
    }
    let chars: Vec<char> = w.chars().collect();
    for i in 1..chars.len() {
        if chars[i - 1].is_lowercase() && chars[i].is_uppercase() {
            return true;
        }
    }
    false
}

fn has_digit(w: &str) -> bool {
    w.chars().any(|c| c.is_ascii_digit())
}

fn adjust_case(original: &str, candidate: &str) -> String {
    let orig_chars: Vec<char> = original.chars().collect();
    let cand_chars: Vec<char> = candidate.chars().collect();
    if orig_chars.is_empty() || cand_chars.is_empty() {
        return candidate.to_string();
    }
    // all upper
    if orig_chars.iter().all(|c| !c.is_alphabetic() || c.is_uppercase()) && orig_chars.iter().any(|c| c.is_alphabetic()) {
        return candidate.to_uppercase();
    }
    // first upper, rest lower
    if orig_chars[0].is_uppercase() && orig_chars[1..].iter().all(|c| !c.is_alphabetic() || c.is_lowercase()) {
        let mut s = candidate.to_string();
        if let Some(first) = s.chars().next() {
            s = first.to_uppercase().collect::<String>() + &s[first.len_utf8()..];
        }
        return s;
    }
    candidate.to_lowercase()
}

fn correct_word(symspell: &SymSpell, word: &str) -> String {
    let len = word.chars().count();
    if len < 3 {
        return word.to_string();
    }
    if has_digit(word) {
        return word.to_string();
    }
    if is_snake_or_camel(word) {
        return word.to_string();
    }
    // If word is already known, keep it.
    if symspell.words.contains_key(&word.to_lowercase()) {
        return word.to_string();
    }
    match symspell.lookup(word) {
        Some(cand) => adjust_case(word, &cand),
        None => word.to_string(),
    }
}

// ---------------------------------------------------------------------------
// EN / RU engines (shared logic)
// ---------------------------------------------------------------------------

macro_rules! impl_lang_engine {
    ($name:ident, $direct_commit:expr, $symspell:expr, $dict_name:expr) => {
        #[derive(Debug)]
        pub struct $name {
            pub state: EngineState,
            pub preedit: String,
            pub symspell: &'static SymSpell,
            pub direct_mode: bool,
        }

        impl InputEngine for $name {
            fn state(&self) -> EngineState {
                self.state
            }
            fn reset(&mut self) {
                self.state = EngineState::Idle;
                self.preedit.clear();
            }
            fn set_direct_mode(&mut self, direct: bool) {
                self.direct_mode = direct;
            }
            fn flush_preedit(&mut self) -> EngineAction {
                if !self.preedit.is_empty() {
                    let w = self.preedit.clone();
                    self.preedit.clear();
                    self.state = EngineState::Idle;
                    return EngineAction::Commit(w);
                }
                EngineAction::Consume
            }
            fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
                if !event.pressed {
                    // Release of a control char we forwarded: consume if printable release?
                    if event.utf8.chars().all(|c| c.is_control()) && !event.utf8.is_empty() {
                        return EngineAction::Forward;
                    }
                    if event.utf8.is_empty() {
                        return EngineAction::Forward;
                    }
                    return EngineAction::Consume;
                }

                let utf8 = event.utf8.clone();

                if self.direct_mode {
                    // Direct EN: pass everything through to virtual_keyboard_v1
                    // (the terminal handles repeat). Direct RU: commit printable chars.
                    if $direct_commit {
                        if !utf8.is_empty() && utf8.chars().all(|c| c.is_control()) {
                            return EngineAction::Forward;
                        }
                        if utf8.is_empty() {
                            return EngineAction::Forward;
                        }
                        self.preedit.clear();
                        self.state = EngineState::Idle;
                        return EngineAction::Commit(utf8);
                    }
                    return EngineAction::Forward;
                }

                // Control characters: pass through, finalizing preedit where sensible.
                if !utf8.is_empty() && utf8.chars().all(|c| c.is_control()) {
                    match utf8.as_str() {
                        "\x08" => {
                            // Backspace
                            if !self.preedit.is_empty() {
                                self.preedit.pop();
                                if self.preedit.is_empty() {
                                    self.state = EngineState::Idle;
                                    return EngineAction::SetPreedit {
                                        text: String::new(),
                                        cursor_begin: 0,
                                        cursor_end: 0,
                                    };
                                }
                                let p = self.preedit.clone();
                                return EngineAction::SetPreedit {
                                    text: p.clone(),
                                    cursor_begin: p.len() as i32,
                                    cursor_end: p.len() as i32,
                                };
                            }
                            return EngineAction::Forward;
                        }
                        "\x1b" => {
                            // Esc: commit preedit without correction, then forward.
                            if !self.preedit.is_empty() {
                                let w = self.preedit.clone();
                                self.preedit.clear();
                                self.state = EngineState::Idle;
                                return EngineAction::CommitAndForward(w);
                            }
                            return EngineAction::Forward;
                        }
                        "\r" | "\n" => {
                            // Enter: correct + commit preedit, then forward Enter.
                            if !self.preedit.is_empty() {
                                let corrected = correct_word(&self.symspell, &self.preedit);
                                self.preedit.clear();
                                self.state = EngineState::Idle;
                                return EngineAction::CommitAndForward(corrected);
                            }
                            return EngineAction::Forward;
                        }
                        "\t" => {
                            // Tab: correct + commit preedit, then forward Tab.
                            if !self.preedit.is_empty() {
                                let corrected = correct_word(&self.symspell, &self.preedit);
                                self.preedit.clear();
                                self.state = EngineState::Idle;
                                return EngineAction::CommitAndForward(corrected);
                            }
                            return EngineAction::Forward;
                        }
                        _ => return EngineAction::Forward,
                    }
                }

                if utf8.is_empty() {
                    return EngineAction::Forward;
                }

                let c = utf8.chars().next().unwrap();

                // Separator: finalize word.
                if is_separator(c) {
                    if self.preedit.is_empty() {
                        return EngineAction::Forward;
                    }
                    let corrected = correct_word(&self.symspell, &self.preedit);
                    let out = format!("{}{}", corrected, utf8);
                    self.preedit.clear();
                    self.state = EngineState::Idle;
                    return EngineAction::Commit(out);
                }

                // Printable: accumulate.
                self.preedit.push_str(&utf8);
                self.state = EngineState::Composing;
                let p = self.preedit.clone();
                EngineAction::SetPreedit {
                    text: p.clone(),
                    cursor_begin: p.len() as i32,
                    cursor_end: p.len() as i32,
                }
            }
        }

        impl $name {
            pub fn new() -> Self {
                Self {
                    state: EngineState::Idle,
                    preedit: String::new(),
                    symspell: $symspell,
                    direct_mode: false,
                }
            }
            pub fn dict_len(&self) -> usize {
                self.symspell.words.len()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}

impl_lang_engine!(EnglishEngine, false, en_symspell(), "EN");
impl_lang_engine!(RussianEngine, true, ru_symspell(), "RU");

// ---------------------------------------------------------------------------
// JP engine (placeholder)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct JapaneseEngine {
    pub state: EngineState,
    pub preedit: String,
    pub symspell: SymSpell,
    pub direct_mode: bool,
}

impl InputEngine for JapaneseEngine {
    fn state(&self) -> EngineState {
        self.state
    }
    fn reset(&mut self) {
        self.state = EngineState::Idle;
        self.preedit.clear();
    }
    fn set_direct_mode(&mut self, direct: bool) {
        self.direct_mode = direct;
    }
    fn flush_preedit(&mut self) -> EngineAction {
        if !self.preedit.is_empty() {
            let w = self.preedit.clone();
            self.preedit.clear();
            self.state = EngineState::Idle;
            return EngineAction::Commit(w);
        }
        EngineAction::Consume
    }
    fn handle_key(&mut self, event: KeyEvent) -> EngineAction {
        if self.direct_mode {
            return EngineAction::Forward;
        }
        if !event.pressed {
            if event.utf8.is_empty() {
                return EngineAction::Forward;
            }
            return EngineAction::Consume;
        }
        if event.utf8.is_empty() {
            return EngineAction::Forward;
        }
        let utf8 = event.utf8.clone();
        if utf8.chars().all(|c| c.is_control()) {
            if !self.preedit.is_empty() {
                let w = self.preedit.clone();
                self.preedit.clear();
                self.state = EngineState::Idle;
                return EngineAction::CommitAndForward(w);
            }
            return EngineAction::Forward;
        }
        if is_separator(utf8.chars().next().unwrap()) {
            if !self.preedit.is_empty() {
                let w = self.preedit.clone();
                self.preedit.clear();
                self.state = EngineState::Idle;
                return EngineAction::Commit(format!("{}{}", w, utf8));
            }
            return EngineAction::Forward;
        }
        self.preedit.push_str(&utf8);
        self.state = EngineState::Composing;
        let p = self.preedit.clone();
        EngineAction::SetPreedit {
            text: p.clone(),
            cursor_begin: p.len() as i32,
            cursor_end: p.len() as i32,
        }
    }
}

impl JapaneseEngine {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn log_dictionary_sizes() {
    info!("loaded {} EN dictionary words", en_symspell().words.len());
    info!("loaded {} RU dictionary words", ru_symspell().words.len());
}

pub fn make_engine(lang: Language) -> Box<dyn InputEngine> {
    match lang {
        Language::En => Box::new(EnglishEngine::new()),
        Language::Ru => Box::new(RussianEngine::new()),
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

    #[test]
    fn english_starts_idle() {
        let e = EnglishEngine::new();
        assert_eq!(e.state(), EngineState::Idle);
    }

    #[test]
    fn control_char_passes_through() {
        let mut e = EnglishEngine::new();
        assert_eq!(e.handle_key(ev(true, "\n")), EngineAction::Forward);
        assert_eq!(e.handle_key(ev(true, "\x1b")), EngineAction::Forward);
        assert_eq!(e.handle_key(ev(true, "\x08")), EngineAction::Forward);
    }

    #[test]
    fn accumulates_preedit() {
        let mut e = EnglishEngine::new();
        assert!(matches!(e.handle_key(ev(true, "h")), EngineAction::SetPreedit { .. }));
        assert!(matches!(e.handle_key(ev(true, "i")), EngineAction::SetPreedit { .. }));
    }

    #[test]
    fn separator_commits_word() {
        let mut e = EnglishEngine::new();
        e.handle_key(ev(true, "h"));
        e.handle_key(ev(true, "i"));
        let a = e.handle_key(ev(true, " "));
        assert!(matches!(a, EngineAction::Commit(_)));
        if let EngineAction::Commit(s) = a {
            assert_eq!(s, "hi ");
        }
    }

    #[test]
    fn backspace_edits_preedit() {
        let mut e = EnglishEngine::new();
        e.handle_key(ev(true, "a"));
        e.handle_key(ev(true, "b"));
        let a = e.handle_key(ev(true, "\x08"));
        assert!(matches!(a, EngineAction::SetPreedit { .. }));
        if let EngineAction::SetPreedit { text, .. } = a {
            assert_eq!(text, "a");
        }
    }

    #[test]
    fn esc_commits_without_correction() {
        let mut e = EnglishEngine::new();
        e.handle_key(ev(true, "t"));
        e.handle_key(ev(true, "eh"));
        let a = e.handle_key(ev(true, "\x1b"));
        assert!(matches!(a, EngineAction::CommitAndForward(_)));
        if let EngineAction::CommitAndForward(s) = a {
            assert_eq!(s, "teh");
        }
    }

    #[test]
    fn short_word_not_corrected() {
        // Two-letter words must never be corrected, even if a frequent
        // candidate exists in the built-in dictionary.
        let mut s = SymSpell::new();
        s.add_word("the", 100);
        assert_eq!(correct_word(&s, "eh"), "eh");
    }

    #[test]
    fn digit_word_not_corrected() {
        let mut s = SymSpell::new();
        s.add_word("abc", 100);
        assert_eq!(correct_word(&s, "a1"), "a1");
        assert_eq!(correct_word(&s, "ab1c"), "ab1c");
    }

    #[test]
    fn symspell_lookup() {
        let mut s = SymSpell::new();
        s.add_word("hello", 10);
        s.add_word("world", 5);
        // misspelling
        let r = s.lookup("helo");
        assert_eq!(r, Some("hello".to_string()));
    }

    #[test]
    fn en_typo_corrected_on_space() {
        let mut e = EnglishEngine::new();
        e.handle_key(ev(true, "t"));
        e.handle_key(ev(true, "e"));
        e.handle_key(ev(true, "h"));
        let a = e.handle_key(ev(true, " "));
        if let EngineAction::Commit(s) = a {
            assert_eq!(s, "the ");
        } else {
            panic!("expected commit");
        }
    }

    #[test]
    fn en_esc_commits_raw() {
        let mut e = EnglishEngine::new();
        e.handle_key(ev(true, "t"));
        e.handle_key(ev(true, "e"));
        e.handle_key(ev(true, "h"));
        let a = e.handle_key(ev(true, "\x1b"));
        if let EngineAction::CommitAndForward(s) = a {
            assert_eq!(s, "teh");
        } else {
            panic!("expected commit-and-forward");
        }
    }

    #[test]
    fn dictionaries_loaded() {
        // FrequencyWords 50k lists are embedded verbatim (no duplicates).
        assert_eq!(EnglishEngine::new().dict_len(), 50_000);
        assert_eq!(RussianEngine::new().dict_len(), 50_000);
    }

    #[test]
    fn non_direct_en_and_ru_buffer_letters_in_preedit() {
        let mut engines: Vec<Box<dyn InputEngine>> =
            vec![Box::new(EnglishEngine::new()), Box::new(RussianEngine::new())];
        for engine in &mut engines {
            engine.set_direct_mode(false);
            let action = engine.handle_key(ev(true, "a"));
            match action {
                EngineAction::SetPreedit {
                    text,
                    cursor_begin,
                    cursor_end,
                } => {
                    assert_eq!(text, "a");
                    assert_eq!(cursor_begin, 1);
                    assert_eq!(cursor_end, 1);
                }
                other => panic!("expected SetPreedit, got {other:?}"),
            }
        }
    }

    #[test]
    fn direct_en_forwards_but_direct_ru_commits() {
        let mut en = EnglishEngine::new();
        en.set_direct_mode(true);
        assert_eq!(en.handle_key(ev(true, "j")), EngineAction::Forward);

        let mut ru = RussianEngine::new();
        ru.set_direct_mode(true);
        assert_eq!(ru.handle_key(ev(true, "ф")), EngineAction::Commit("ф".into()));
    }

    #[test]
    fn language_cycle() {
        assert_eq!(Language::En.next(), Language::Ru);
        assert_eq!(Language::Ru.next(), Language::En);
        assert_eq!(Language::Jp.next(), Language::En);
    }
}
