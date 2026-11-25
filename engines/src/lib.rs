//! Pure business logic for input engines (EN, RU, JP).
//!
//! This crate has no Wayland dependencies.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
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
    /// Commit text written by the user (Esc / Shift+Space) and remember the
    /// word so autocorrect will never replace it again.
    CommitAndRemember(String),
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

/// Distance 2 destroys Russian inflections, so only single edits are corrected.
const MAX_EDIT_DISTANCE: usize = 1;
/// Shorter words (including three-letter typos) are always left alone.
const MIN_CORRECT_LEN: usize = 4;

/// Built-in frequency dictionaries (word count per line), taken from
/// hermitdave/FrequencyWords 2018.
pub const EN_DICT: &str = include_str!("dicts/en.txt");
/// Full Russian wordform list (ru_full.txt): used as the "known word" set.
pub const RU_DICT: &str = include_str!("dicts/ru.txt");
/// Top Russian forms (ru_50k.txt): used to build the SymSpell suggestion index.
pub const RU_SUGGEST_DICT: &str = include_str!("dicts/ru_top.txt");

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

/// Stable 64-bit FNV-1a. The full Russian list has >1.4M forms; storing only
/// hashes keeps the "known word" set small while collisions stay negligible.
fn word_hash(word: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in word.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn normalize_word(word: &str) -> String {
    word.trim().to_lowercase()
}

static RU_KNOWN: OnceLock<HashSet<u64>> = OnceLock::new();

fn ru_known_words() -> &'static HashSet<u64> {
    RU_KNOWN.get_or_init(|| {
        RU_DICT
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(|word| word_hash(&normalize_word(word)))
            .collect()
    })
}

// Words the user explicitly committed with Esc / Shift+Space are never fixed.
static USER_WORDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn user_words() -> &'static Mutex<HashSet<String>> {
    USER_WORDS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Load `~/.local/share/reji/user_dict.txt` contents (one word per line).
/// Returns the number of words added.
pub fn load_user_dictionary(text: &str) -> usize {
    let mut loaded = 0;
    match user_words().lock() {
        Ok(mut words) => {
            for line in text.lines() {
                let word = normalize_word(line);
                if !word.is_empty() && words.insert(word) {
                    loaded += 1;
                }
            }
        }
        Err(poisoned) => {
            let mut words = poisoned.into_inner();
            for line in text.lines() {
                let word = normalize_word(line);
                if !word.is_empty() && words.insert(word) {
                    loaded += 1;
                }
            }
        }
    }
    loaded
}

/// Add one user word to the in-memory dictionary. The frontend persists it.
pub fn add_user_word(word: &str) -> bool {
    let word = normalize_word(word);
    if word.is_empty() {
        return false;
    }
    match user_words().lock() {
        Ok(mut words) => words.insert(word),
        Err(poisoned) => poisoned.into_inner().insert(word),
    }
}

fn is_user_word(word: &str) -> bool {
    let word = normalize_word(word);
    match user_words().lock() {
        Ok(words) => words.contains(&word),
        Err(poisoned) => poisoned.into_inner().contains(&word),
    }
}

// Dictionaries are built once and shared by all engine instances. Loading 50k
// words four times (two logs + two engines) would waste startup time and RAM.
static EN_SYMSPELL: OnceLock<SymSpell> = OnceLock::new();
static RU_SYMSPELL: OnceLock<SymSpell> = OnceLock::new();

fn en_symspell() -> &'static SymSpell {
    EN_SYMSPELL.get_or_init(|| load_builtin(EN_DICT))
}

fn ru_symspell() -> &'static SymSpell {
    RU_SYMSPELL.get_or_init(|| load_builtin(RU_SUGGEST_DICT))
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

    /// SymSpell deletion keys: remove at most `max` characters (never more).
    /// The zero-deletion key (the word itself) is required to find insertions
    /// when `max_edit_distance == 1`.
    fn delete_variants(word: &str, max: usize, result: &mut HashSet<String>) {
        if word.is_empty() {
            return;
        }
        result.insert(word.to_string());
        if max == 0 {
            return;
        }
        let chars: Vec<char> = word.chars().collect();
        let n = chars.len();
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

fn correct_word(symspell: &SymSpell, word: &str, use_full_ru: bool) -> String {
    let lower = word.to_lowercase();
    // Known words (including user overrides) are never replaced by a more
    // frequent neighbour.
    if is_user_word(&lower)
        || (use_full_ru && ru_known_words().contains(&word_hash(&lower)))
        || symspell.words.contains_key(&lower)
    {
        return word.to_string();
    }
    if word.chars().count() < MIN_CORRECT_LEN {
        return word.to_string();
    }
    if has_digit(word) {
        return word.to_string();
    }
    if is_snake_or_camel(word) {
        return word.to_string();
    }
    match symspell.lookup(word) {
        Some(cand) => adjust_case(word, &cand),
        None => word.to_string(),
    }
}

/// Russian printable input: punctuation, symbols (№) and digits must be
/// committed from the RU keymap, never forwarded to the virtual keyboard.
fn is_ru_finalizer(c: char) -> bool {
    !c.is_alphanumeric() || c.is_ascii_digit()
}

// ---------------------------------------------------------------------------
// EN / RU engines (shared logic)
// ---------------------------------------------------------------------------

macro_rules! impl_lang_engine {
    ($name:ident, $direct_commit:expr, $ru_mode:expr, $symspell:expr, $dict_name:expr, $use_full_ru:expr) => {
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
                            // Esc: cancel correction, commit raw word and remember it.
                            if !self.preedit.is_empty() {
                                let w = self.preedit.clone();
                                self.preedit.clear();
                                self.state = EngineState::Idle;
                                let _ = add_user_word(&w);
                                return EngineAction::CommitAndRemember(w);
                            }
                            return EngineAction::Forward;
                        }
                        "\r" | "\n" => {
                            // Enter: correct + commit preedit, then forward Enter.
                            if !self.preedit.is_empty() {
                                let corrected = correct_word(&self.symspell, &self.preedit, $use_full_ru);
                                self.preedit.clear();
                                self.state = EngineState::Idle;
                                return EngineAction::CommitAndForward(corrected);
                            }
                            return EngineAction::Forward;
                        }
                        "\t" => {
                            // Tab: correct + commit preedit, then forward Tab.
                            if !self.preedit.is_empty() {
                                let corrected = correct_word(&self.symspell, &self.preedit, $use_full_ru);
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

                let c = match utf8.chars().next() {
                    Some(c) => c,
                    None => return EngineAction::Forward,
                };

                // Shift+Space: cancel correction and commit the raw word with
                // a space in one step.
                if c == ' ' && event.modifiers.shift && !self.preedit.is_empty() {
                    let w = self.preedit.clone();
                    self.preedit.clear();
                    self.state = EngineState::Idle;
                    let _ = add_user_word(&w);
                    return EngineAction::CommitAndRemember(format!("{} ", w));
                }

                // Russian punctuation/symbols/digits are printable text from
                // the RU keymap: commit them, never forward to virtual keyboard.
                if $ru_mode && is_ru_finalizer(c) {
                    if self.preedit.is_empty() {
                        return EngineAction::Commit(utf8);
                    }
                    let corrected = correct_word(&self.symspell, &self.preedit, $use_full_ru);
                    let out = format!("{}{}", corrected, utf8);
                    self.preedit.clear();
                    self.state = EngineState::Idle;
                    return EngineAction::Commit(out);
                }

                // Separator: finalize word (EN keeps the previous behaviour).
                if is_separator(c) {
                    if self.preedit.is_empty() {
                        return EngineAction::Forward;
                    }
                    let corrected = correct_word(&self.symspell, &self.preedit, $use_full_ru);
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
                if $use_full_ru {
                    ru_known_words().len()
                } else {
                    self.symspell.words.len()
                }
            }
            pub fn suggestion_dict_len(&self) -> usize {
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

impl_lang_engine!(EnglishEngine, false, false, en_symspell(), "EN", false);
impl_lang_engine!(RussianEngine, true, true, ru_symspell(), "RU", true);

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
    info!("loaded {} RU dictionary words", ru_known_words().len());
    info!(
        "loaded {} RU suggestion words (edit distance {})",
        ru_symspell().words.len(),
        MAX_EDIT_DISTANCE
    );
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

    fn ev_shift(pressed: bool, utf8: &str) -> KeyEvent {
        KeyEvent {
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            ..ev(pressed, utf8)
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
        assert!(matches!(a, EngineAction::CommitAndRemember(_)));
        if let EngineAction::CommitAndRemember(s) = a {
            assert_eq!(s, "teh");
        }
        assert!(is_user_word("teh"));
    }

    #[test]
    fn short_word_not_corrected() {
        // Words shorter than four characters must never be corrected, even
        // if a frequent candidate exists in the built-in dictionary.
        let mut s = SymSpell::new();
        s.add_word("the", 100);
        assert_eq!(correct_word(&s, "eh", false), "eh");
        assert_eq!(correct_word(&s, "teh", false), "teh");
    }

    #[test]
    fn digit_word_not_corrected() {
        let mut s = SymSpell::new();
        s.add_word("abc", 100);
        assert_eq!(correct_word(&s, "a1", false), "a1");
        assert_eq!(correct_word(&s, "ab1c", false), "ab1c");
    }

    #[test]
    fn known_word_is_never_replaced_by_a_more_frequent_neighbour() {
        // "helo" is in the dictionary but far less frequent than "hello".
        assert_eq!(correct_word(en_symspell(), "helo", false), "helo");
    }

    #[test]
    fn distance_two_typo_is_not_corrected() {
        // "heloo" (two edits from "hello") must survive with distance = 1.
        assert_eq!(correct_word(en_symspell(), "heloo", false), "hello");
        assert_eq!(correct_word(en_symspell(), "helooo", false), "helooo");
    }

    #[test]
    fn user_dictionary_blocks_correction() {
        let word = "zzzqwerty";
        assert_eq!(correct_word(en_symspell(), word, false), word); // not a known typo
        load_user_dictionary(&format!("{word}\n"));
        assert!(is_user_word(word));
        assert_eq!(correct_word(en_symspell(), word, false), word);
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
        for ch in "heloo".chars() {
            e.handle_key(ev(true, &ch.to_string()));
        }
        let a = e.handle_key(ev(true, " "));
        if let EngineAction::Commit(s) = a {
            assert_eq!(s, "hello ");
        } else {
            panic!("expected commit");
        }
    }

    #[test]
    fn en_esc_commits_raw() {
        let mut e = EnglishEngine::new();
        for ch in "teh".chars() {
            e.handle_key(ev(true, &ch.to_string()));
        }
        let a = e.handle_key(ev(true, "\x1b"));
        if let EngineAction::CommitAndRemember(s) = a {
            assert_eq!(s, "teh");
        } else {
            panic!("expected commit-and-remember");
        }
    }

    #[test]
    fn dictionaries_loaded() {
        // EN: 50k; RU: full wordform list, with a separate 50k suggestion index.
        assert_eq!(EnglishEngine::new().dict_len(), 50_000);
        assert_eq!(RussianEngine::new().dict_len(), 1_423_050);
        assert_eq!(RussianEngine::new().suggestion_dict_len(), 50_000);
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
    fn ru_punctuation_and_digits_are_committed_not_forwarded() {
        let mut ru = RussianEngine::new();
        ru.set_direct_mode(false);

        // Empty preedit: punctuation and digits are printable text from the
        // RU keymap, so they must go through commit_string.
        assert_eq!(ru.handle_key(ev(true, ",")), EngineAction::Commit(",".into()));
        assert_eq!(ru.handle_key(ev(true, "№")), EngineAction::Commit("№".into()));
        assert_eq!(ru.handle_key(ev(true, "7")), EngineAction::Commit("7".into()));

        // With a word in preedit: corrected word + Russian punctuation.
        for ch in "потомуу".chars() {
            assert!(matches!(ru.handle_key(ev(true, &ch.to_string())), EngineAction::SetPreedit { .. }));
        }
        assert_eq!(
            ru.handle_key(ev(true, ",")),
            EngineAction::Commit("потому,".into())
        );
    }

    #[test]
    fn ru_full_wordforms_are_never_corrected() {
        // "приветом" is a rare form present only in the full wordform list.
        assert_eq!(correct_word(ru_symspell(), "приветом", true), "приветом");
        // A typo absent from the full list still gets a distance-1 suggestion.
        assert_eq!(correct_word(ru_symspell(), "потомуу", true), "потому");
    }

    #[test]
    fn shift_space_commits_raw_word_with_space_and_remembers_it() {
        let mut en = EnglishEngine::new();
        for ch in "wrold".chars() {
            en.handle_key(ev(true, &ch.to_string()));
        }
        let a = en.handle_key(ev_shift(true, " "));
        assert_eq!(a, EngineAction::CommitAndRemember("wrold ".into()));
        assert!(is_user_word("wrold"));
        assert_eq!(en.state(), EngineState::Idle);
    }

    #[test]
    fn language_cycle() {
        assert_eq!(Language::En.next(), Language::Ru);
        assert_eq!(Language::Ru.next(), Language::En);
        assert_eq!(Language::Jp.next(), Language::En);
    }
}
