use std::collections::HashSet;

use anyhow::{Result, anyhow};
use tracing::warn;

use crate::{EngineAction, EngineState, InputEngine, KeyEvent as RejiKeyEvent, Modifiers};

use super::client::MozcIpcClient;
use super::proto::{
    Input, KeyEvent as MozcKeyEvent, Output, SessionCommand, composition_mode, input_type,
    modifier_key, session_command_type, special_key,
};

// X11/xkb keysym values; using numbers keeps `engines` free of UI toolkits.
const KEY_SPACE: u32 = 0x020;
const KEY_BACKSPACE: u32 = 0xff08;
const KEY_TAB: u32 = 0xff09;
const KEY_RETURN: u32 = 0xff0d;
const KEY_ESCAPE: u32 = 0xff1b;
const KEY_ISO_LEFT_TAB: u32 = 0xfe20;
const KEY_KP_ENTER: u32 = 0xff8d;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;

/// Transport abstraction so engine tests never need a running mozc_server.
pub trait MozcClient: Send {
    fn call(&mut self, input: Input) -> Result<Output>;

    /// Reset transport-level state after a failed RPC. The IPC client uses
    /// this to forget that it already spawned `mozc_server`.
    fn on_error(&mut self) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MozcCandidate {
    pub value: String,
    pub index: u32,
    pub id: Option<i32>,
}

/// Japanese composition mode reported by Mozc (`status.mode`). The label is
/// what `reji watch` prints for Waybar while the JP engine is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JpMode {
    #[default]
    Hiragana,
    FullKatakana,
    HalfKatakana,
    Direct,
    HalfAscii,
    FullAscii,
}

impl JpMode {
    /// Map a Mozc `CompositionMode` value to a displayable submode.
    pub fn from_proto(mode: i32) -> Self {
        match mode {
            composition_mode::DIRECT => Self::Direct,
            composition_mode::FULL_KATAKANA => Self::FullKatakana,
            composition_mode::HALF_ASCII => Self::HalfAscii,
            composition_mode::FULL_ASCII => Self::FullAscii,
            composition_mode::HALF_KATAKANA => Self::HalfKatakana,
            _ => Self::Hiragana,
        }
    }

    pub fn to_proto(self) -> i32 {
        match self {
            Self::Direct => composition_mode::DIRECT,
            Self::Hiragana => composition_mode::HIRAGANA,
            Self::FullKatakana => composition_mode::FULL_KATAKANA,
            Self::HalfAscii => composition_mode::HALF_ASCII,
            Self::FullAscii => composition_mode::FULL_ASCII,
            Self::HalfKatakana => composition_mode::HALF_KATAKANA,
        }
    }

    /// Short indicator for the Waybar module.
    pub fn text(self) -> &'static str {
        match self {
            Self::Hiragana => "あ",
            Self::FullKatakana => "ア",
            Self::HalfKatakana => "ｱ",
            Self::Direct | Self::HalfAscii | Self::FullAscii => "A",
        }
    }

    /// Human-readable name used in the Waybar tooltip.
    pub fn name(self) -> &'static str {
        match self {
            Self::Hiragana => "Hiragana",
            Self::FullKatakana => "FullKatakana",
            Self::HalfKatakana => "HalfKatakana",
            Self::Direct => "Direct",
            Self::HalfAscii => "HalfAscii",
            Self::FullAscii => "FullAscii",
        }
    }

    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Hiragana => "Japanese (Hiragana)",
            Self::FullKatakana => "Japanese (FullKatakana)",
            Self::HalfKatakana => "Japanese (HalfKatakana)",
            Self::Direct => "Japanese (Direct)",
            Self::HalfAscii => "Japanese (HalfAscii)",
            Self::FullAscii => "Japanese (FullAscii)",
        }
    }
}

/// Pure result of translating one Mozc `Output`. Candidates are kept for the
/// future popup UI; the current frontend only consumes `action`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MozcResponse {
    pub action: EngineAction,
    pub preedit: String,
    pub cursor: usize,
    pub candidates: Vec<MozcCandidate>,
    pub focused_index: Option<u32>,
    pub candidate_count: u32,
    pub state: EngineState,
    /// Composition mode from `status.mode`; used by `reji watch`.
    pub mode: JpMode,
}

#[derive(Default)]
pub struct MozcEngine {
    client: Option<Box<dyn MozcClient>>,
    session_id: Option<u64>,
    preedit: String,
    state: EngineState,
    mode: JpMode,
    /// Keys whose press was consumed by Mozc; their releases must be consumed
    /// instead of producing a virtual-key up without a matching down.
    consumed_keys: HashSet<u32>,
    last_response: Option<MozcResponse>,
}

impl MozcEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_client(client: Box<dyn MozcClient>) -> Self {
        Self {
            client: Some(client),
            ..Self::default()
        }
    }

    pub fn last_response(&self) -> Option<&MozcResponse> {
        self.last_response.as_ref()
    }

    fn ensure_session(&mut self) -> Result<()> {
        if self.client.is_none() {
            self.client = Some(Box::new(MozcIpcClient::new()));
        }
        if self.session_id.is_some() {
            return Ok(());
        }

        let client = self
            .client
            .as_mut()
            .ok_or_else(|| anyhow!("Mozc client is unavailable"))?;
        let created = client.call(Input {
            command_type: input_type::CREATE_SESSION,
            ..Input::default()
        })?;
        let id = created
            .id
            .ok_or_else(|| anyhow!("CREATE_SESSION returned no session id"))?;
        client.call(Input {
            command_type: input_type::SEND_COMMAND,
            id: Some(id),
            key: None,
            command: Some(SessionCommand {
                command_type: session_command_type::TURN_ON_IME,
                composition_mode: Some(self.mode.to_proto()),
            }),
        })?;
        self.session_id = Some(id);
        Ok(())
    }

    fn send_input_once(&mut self, mut input: Input) -> Result<Output> {
        self.ensure_session()?;
        let id = self
            .session_id
            .ok_or_else(|| anyhow!("Mozc session is unavailable"))?;
        input.id = Some(id);
        let client = self
            .client
            .as_mut()
            .ok_or_else(|| anyhow!("Mozc client is unavailable"))?;
        client.call(input)
    }

    /// A broken pipe usually means `mozc_server` restarted. Drop the session,
    /// let the transport reconnect (and respawn the server if needed), create
    /// a fresh session, then try the original input exactly one more time.
    fn send_input(&mut self, input: Input) -> Result<Output> {
        match self.send_input_once(input.clone()) {
            Ok(output) => Ok(output),
            Err(first) => {
                warn!("Mozc IPC failed ({first:#}); reconnecting and retrying once");
                if let Some(client) = self.client.as_mut() {
                    client.on_error();
                }
                self.session_id = None;
                self.send_input_once(input)
                    .map_err(|second| anyhow!("Mozc IPC failed after retry: {second:#}"))
            }
        }
    }

    fn send_session_command(&mut self, command_type: i32) -> Result<Output> {
        self.send_input(Input {
            command_type: input_type::SEND_COMMAND,
            id: None,
            key: None,
            command: Some(SessionCommand {
                command_type,
                composition_mode: None,
            }),
        })
    }

    fn send_key(&mut self, key: MozcKeyEvent) -> Result<Output> {
        self.send_input(Input {
            command_type: input_type::SEND_KEY,
            id: None,
            key: Some(key),
            command: None,
        })
    }

    fn apply_output(&mut self, output: &Output) -> MozcResponse {
        let response = parse_output(output);
        self.preedit = response.preedit.clone();
        self.state = response.state;
        // A response without status/mode must not reset a known submode.
        if output
            .status
            .as_ref()
            .and_then(|status| status.mode)
            .or(output.mode)
            .is_some()
        {
            self.mode = response.mode;
        }
        self.last_response = Some(response.clone());
        response
    }

    fn revert_if_active(&mut self) {
        if self.session_id.is_some()
            && let Err(e) = self.send_session_command(session_command_type::REVERT)
        {
            warn!("failed to revert Mozc composition: {e:#}");
        }
    }
}

fn has_bypass_modifier(modifiers: Modifiers) -> bool {
    modifiers.ctrl || modifiers.alt || modifiers.super_key
}

fn is_space(event: &RejiKeyEvent) -> bool {
    event.keysym == KEY_SPACE || event.utf8 == " "
}

fn special_key(event: &RejiKeyEvent) -> Option<i32> {
    match event.keysym {
        KEY_BACKSPACE => return Some(special_key::BACKSPACE),
        KEY_TAB | KEY_ISO_LEFT_TAB => return Some(special_key::TAB),
        KEY_RETURN | KEY_KP_ENTER => return Some(special_key::ENTER),
        KEY_ESCAPE => return Some(special_key::ESCAPE),
        KEY_LEFT => return Some(special_key::LEFT),
        KEY_RIGHT => return Some(special_key::RIGHT),
        KEY_UP => return Some(special_key::UP),
        KEY_DOWN => return Some(special_key::DOWN),
        _ => {}
    }
    // Repeat events and tests may not carry a keysym; the UTF-8 field still
    // identifies the control keys produced by the us keymap.
    match event.utf8.as_str() {
        "\r" | "\n" => Some(special_key::ENTER),
        "\x08" => Some(special_key::BACKSPACE),
        "\t" => Some(special_key::TAB),
        "\x1b" => Some(special_key::ESCAPE),
        _ => None,
    }
}

/// `None` means "let the frontend forward the key to the window".
fn map_key(event: &RejiKeyEvent, preedit_empty: bool) -> Option<MozcKeyEvent> {
    if has_bypass_modifier(event.modifiers) {
        return None;
    }

    let mut mozc_key = MozcKeyEvent {
        key_code: None,
        special_key: None,
        modifier_keys: Vec::new(),
        activated: Some(true),
    };

    // Space is a printable ASCII character when there is no composition, but
    // becomes Mozc's candidate/conversion key once preedit exists.
    if is_space(event) {
        if preedit_empty {
            mozc_key.key_code = Some(b' ' as u32);
        } else {
            mozc_key.special_key = Some(special_key::SPACE);
        }
        return Some(mozc_key);
    }

    if let Some(special) = special_key(event) {
        if preedit_empty {
            return None;
        }
        mozc_key.special_key = Some(special);
        return Some(mozc_key);
    }

    let mut chars = event.utf8.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if !ch.is_ascii() || ch.is_ascii_control() || ch == ' ' {
        return None;
    }

    mozc_key.key_code = Some(ch as u32);
    if event.modifiers.shift {
        mozc_key.modifier_keys.push(modifier_key::SHIFT);
    }
    Some(mozc_key)
}

fn preedit_text_and_cursor(preedit: &super::proto::Preedit) -> (String, usize) {
    let mut text = String::new();
    for segment in &preedit.segments {
        text.push_str(&segment.value);
    }

    // Mozc counts the cursor in characters; `set_preedit_string` needs bytes.
    let wanted = preedit.cursor as usize;
    let mut chars_seen = 0usize;
    let mut bytes = 0usize;
    'outer: for segment in &preedit.segments {
        for ch in segment.value.chars() {
            if chars_seen == wanted {
                break 'outer;
            }
            bytes += ch.len_utf8();
            chars_seen += 1;
        }
    }
    (text, bytes)
}

/// Translate a Mozc `Output` without touching any I/O state.
pub fn parse_output(output: &Output) -> MozcResponse {
    let consumed = output.consumed.unwrap_or(false);
    // Mozc moved the mode into `status`; older responses only have the
    // deprecated top-level field, so keep it as a fallback.
    let mode = output
        .status
        .as_ref()
        .and_then(|status| status.mode)
        .or(output.mode)
        .map(JpMode::from_proto)
        .unwrap_or_default();
    let (preedit, cursor) = output
        .preedit
        .as_ref()
        .map(preedit_text_and_cursor)
        .unwrap_or_default();

    let candidates = output
        .candidate_window
        .as_ref()
        .map(|window| {
            window
                .candidates
                .iter()
                .map(|candidate| MozcCandidate {
                    value: candidate.value.clone(),
                    index: candidate.index,
                    id: candidate.id,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let focused_index = output
        .candidate_window
        .as_ref()
        .and_then(|window| window.focused_index);
    let candidate_count = output
        .candidate_window
        .as_ref()
        .map(|window| window.size)
        .unwrap_or(0);

    // A candidate window can also carry suggestions while the user is still
    // composing (`focused_index` is absent then). Only a focused candidate
    // list means the conversion/selection state.
    let state = if focused_index.is_some() {
        EngineState::Selecting
    } else if !preedit.is_empty() {
        EngineState::Composing
    } else {
        EngineState::Idle
    };

    let action = if !consumed {
        EngineAction::PassThrough
    } else if let Some(text) = output
        .result
        .as_ref()
        .map(|result| result.value.clone())
        .filter(|value| !value.is_empty())
    {
        EngineAction::CommitAndSetPreedit {
            text,
            preedit: preedit.clone(),
            cursor_begin: cursor as i32,
            cursor_end: cursor as i32,
        }
    } else {
        // A missing preedit means the composition disappeared. Sending an
        // explicit empty preedit also covers that case.
        EngineAction::SetPreedit {
            text: preedit.clone(),
            cursor_begin: cursor as i32,
            cursor_end: cursor as i32,
        }
    };

    MozcResponse {
        action,
        preedit,
        cursor,
        candidates,
        focused_index,
        candidate_count,
        state,
        mode,
    }
}

impl InputEngine for MozcEngine {
    fn state(&self) -> EngineState {
        self.state
    }

    fn ensure_ready(&mut self) -> Result<()> {
        self.ensure_session()
    }

    fn jp_mode(&self) -> JpMode {
        self.mode
    }

    fn reset(&mut self) {
        self.revert_if_active();
        self.preedit.clear();
        self.state = EngineState::Idle;
        self.last_response = None;
        self.consumed_keys.clear();
    }

    fn flush_preedit(&mut self) -> EngineAction {
        if self.preedit.is_empty() {
            return EngineAction::Consume;
        }
        self.revert_if_active();
        self.preedit.clear();
        self.state = EngineState::Idle;
        self.last_response = None;
        EngineAction::SetPreedit {
            text: String::new(),
            cursor_begin: 0,
            cursor_end: 0,
        }
    }

    fn deactivate(&mut self) -> EngineAction {
        if self.preedit.is_empty() {
            return EngineAction::Consume;
        }
        // Unfinished composition must not surface in the next focused field.
        self.revert_if_active();
        self.preedit.clear();
        self.state = EngineState::Idle;
        self.last_response = None;
        self.consumed_keys.clear();
        EngineAction::SetPreedit {
            text: String::new(),
            cursor_begin: 0,
            cursor_end: 0,
        }
    }

    fn handle_key(&mut self, event: RejiKeyEvent) -> EngineAction {
        if !event.pressed {
            return if self.consumed_keys.remove(&event.keycode) {
                EngineAction::Consume
            } else {
                EngineAction::PassThrough
            };
        }

        let Some(key) = map_key(&event, self.preedit.is_empty()) else {
            return EngineAction::PassThrough;
        };
        let keycode = event.keycode;
        let output = match self.send_key(key) {
            Ok(output) => output,
            Err(e) => {
                warn!("Mozc IPC failed: {e:#}");
                return EngineAction::PassThrough;
            }
        };
        if !output.consumed.unwrap_or(false) {
            return EngineAction::PassThrough;
        }

        self.consumed_keys.insert(keycode);
        self.apply_output(&output).action
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::KeyEvent;
    use crate::mozc::proto::{
        CandidateWindow, Preedit, Result as MozcResult, Status, candidate_window, composition_mode,
        preedit,
    };
    use anyhow::anyhow;

    #[derive(Debug, Default, Clone)]
    struct FakeClient {
        outputs: Arc<Mutex<VecDeque<Output>>>,
        calls: Arc<Mutex<Vec<Input>>>,
    }

    impl FakeClient {
        fn with_outputs(outputs: Vec<Output>) -> Self {
            Self {
                outputs: Arc::new(Mutex::new(VecDeque::from(outputs))),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn recorded_calls(&self) -> Vec<Input> {
            self.calls.lock().expect("mutex").clone()
        }
    }

    impl MozcClient for FakeClient {
        fn call(&mut self, input: Input) -> Result<Output> {
            self.calls.lock().expect("mutex").push(input);
            Ok(self
                .outputs
                .lock()
                .expect("mutex")
                .pop_front()
                .unwrap_or_default())
        }
    }

    fn event(pressed: bool, keycode: u32, keysym: u32, utf8: &str) -> KeyEvent {
        KeyEvent {
            pressed,
            keycode,
            keysym,
            utf8: utf8.to_string(),
            modifiers: Modifiers::default(),
        }
    }

    fn segment(value: &str) -> preedit::Segment {
        preedit::Segment {
            annotation: preedit::annotation::UNDERLINE,
            value: value.to_string(),
            value_length: value.chars().count() as u32,
        }
    }

    fn preedit(cursor: u32, segments: Vec<preedit::Segment>) -> Preedit {
        Preedit { cursor, segments }
    }

    fn consumed_output(preedit: Option<Preedit>, result: Option<MozcResult>) -> Output {
        Output {
            id: None,
            consumed: Some(true),
            result,
            preedit,
            ..Output::default()
        }
    }

    fn session_outputs() -> Vec<Output> {
        vec![
            Output {
                id: Some(77),
                ..Output::default()
            },
            Output::default(),
        ]
    }

    #[test]
    fn printable_ascii_becomes_mozc_key_code_with_shift_modifier() {
        let lower = map_key(&event(true, 30, 0x61, "a"), true).expect("printable key");
        assert_eq!(lower.key_code, Some(b'a' as u32));
        assert_eq!(lower.special_key, None);
        assert_eq!(lower.modifier_keys, Vec::<i32>::new());
        assert_eq!(lower.activated, Some(true));

        let mut upper = event(true, 30, 0x41, "A");
        upper.modifiers.shift = true;
        let mapped = map_key(&upper, true).expect("shifted key");
        assert_eq!(mapped.key_code, Some(b'A' as u32));
        assert_eq!(mapped.modifier_keys, vec![modifier_key::SHIFT]);
    }

    #[test]
    fn space_is_printable_only_without_preedit() {
        let ev = event(true, 57, KEY_SPACE, " ");
        let plain = map_key(&ev, true).expect("space without preedit");
        assert_eq!(plain.key_code, Some(b' ' as u32));
        assert_eq!(plain.special_key, None);

        let composing = map_key(&ev, false).expect("space with preedit");
        assert_eq!(composing.key_code, None);
        assert_eq!(composing.special_key, Some(special_key::SPACE));
    }

    #[test]
    fn control_keys_are_forwarded_with_empty_preedit_and_consumed_with_preedit() {
        for (keysym, utf8, expected) in [
            (KEY_RETURN, "\r", special_key::ENTER),
            (KEY_BACKSPACE, "\x08", special_key::BACKSPACE),
            (KEY_TAB, "\t", special_key::TAB),
            (KEY_ESCAPE, "\x1b", special_key::ESCAPE),
            // Explicit XKB keysyms catch swapped constants: Left=0xff51,
            // Up=0xff52, Right=0xff53, Down=0xff54.
            (0xff51, "", special_key::LEFT),
            (0xff53, "", special_key::RIGHT),
            (0xff52, "", special_key::UP),
            (0xff54, "", special_key::DOWN),
        ] {
            let ev = event(true, 28, keysym, utf8);
            assert_eq!(map_key(&ev, true), None, "empty preedit must forward");
            let mapped = map_key(&ev, false).expect("control key with preedit");
            assert_eq!(mapped.special_key, Some(expected));
            assert_eq!(mapped.key_code, None);
        }
    }

    #[test]
    fn ctrl_alt_super_are_never_sent_to_mozc() {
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
            let mut ev = event(true, 30, KEY_RETURN, "\r");
            ev.modifiers = modifiers;
            assert_eq!(map_key(&ev, false), None);
            ev.keysym = 0x61;
            ev.utf8 = "a".to_string();
            assert_eq!(map_key(&ev, false), None);
        }
    }

    #[test]
    fn parse_output_concatenates_preedit_and_converts_cursor_to_bytes() {
        let output = consumed_output(
            Some(preedit(
                2,
                vec![segment("あ"), segment("い"), segment("う")],
            )),
            None,
        );
        let response = parse_output(&output);
        assert_eq!(response.preedit, "あいう");
        assert_eq!(response.cursor, 6);
        assert_eq!(response.state, EngineState::Composing);
        assert_eq!(
            response.action,
            EngineAction::SetPreedit {
                text: "あいう".to_string(),
                cursor_begin: 6,
                cursor_end: 6,
            }
        );

        let mid = consumed_output(Some(preedit(1, vec![segment("あ"), segment("い")])), None);
        assert_eq!(parse_output(&mid).cursor, 3);
    }

    #[test]
    fn parse_output_commits_result_and_keeps_candidates() {
        let window = CandidateWindow {
            focused_index: Some(0),
            size: 2,
            candidates: vec![
                candidate_window::Candidate {
                    index: 0,
                    value: "今日".to_string(),
                    id: Some(10),
                },
                candidate_window::Candidate {
                    index: 1,
                    value: "今日は".to_string(),
                    id: Some(11),
                },
            ],
            position: 0,
        };
        let output = Output {
            consumed: Some(true),
            result: Some(MozcResult {
                result_type: 1,
                value: "きょう".to_string(),
            }),
            preedit: Some(preedit(3, vec![segment("は")])),
            candidate_window: Some(window),
            ..Output::default()
        };

        let response = parse_output(&output);
        assert_eq!(
            response.action,
            EngineAction::CommitAndSetPreedit {
                text: "きょう".to_string(),
                preedit: "は".to_string(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
        assert_eq!(response.state, EngineState::Selecting);
        assert_eq!(response.candidate_count, 2);
        assert_eq!(response.focused_index, Some(0));
        assert_eq!(
            response.candidates,
            vec![
                MozcCandidate {
                    value: "今日".to_string(),
                    index: 0,
                    id: Some(10),
                },
                MozcCandidate {
                    value: "今日は".to_string(),
                    index: 1,
                    id: Some(11),
                },
            ]
        );
    }

    #[test]
    fn unconsumed_output_never_changes_text() {
        let output = Output {
            consumed: Some(false),
            result: Some(MozcResult {
                result_type: 1,
                value: "unused".to_string(),
            }),
            preedit: Some(preedit(0, vec![segment("x")])),
            ..Output::default()
        };
        assert_eq!(parse_output(&output).action, EngineAction::PassThrough);
    }

    #[test]
    fn engine_creates_session_and_consumes_key_press_and_release() {
        let mut outputs = session_outputs();
        outputs.push(consumed_output(Some(preedit(1, vec![segment("き")])), None));
        let fake = FakeClient::with_outputs(outputs);
        let calls = fake.clone();
        let mut engine = MozcEngine::with_client(Box::new(fake));
        assert_eq!(
            engine.handle_key(event(true, 30, 0x6b, "k")),
            EngineAction::SetPreedit {
                text: "き".to_string(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
        assert_eq!(engine.state(), EngineState::Composing);
        assert_eq!(
            engine.handle_key(event(false, 30, 0x6b, "k")),
            EngineAction::Consume
        );

        let response = engine.last_response().expect("last response");
        assert_eq!(response.preedit, "き");
        assert_eq!(response.candidates, Vec::<MozcCandidate>::new());

        let calls = calls.recorded_calls();
        assert_eq!(calls.len(), 3, "release must not reach IPC");
        assert_eq!(calls[0].command_type, input_type::CREATE_SESSION);
        assert_eq!(calls[1].command_type, input_type::SEND_COMMAND);
        assert_eq!(
            calls[1]
                .command
                .as_ref()
                .expect("turn-on command")
                .command_type,
            session_command_type::TURN_ON_IME
        );
        assert_eq!(calls[2].command_type, input_type::SEND_KEY);
        assert_eq!(calls[2].id, Some(77));
    }

    #[test]
    fn empty_preedit_control_key_does_not_reach_ipc() {
        let fake = FakeClient::with_outputs(Vec::new());
        let calls = fake.clone();
        let mut engine = MozcEngine::with_client(Box::new(fake));
        assert_eq!(
            engine.handle_key(event(true, 28, KEY_RETURN, "\r")),
            EngineAction::PassThrough
        );
        assert!(calls.recorded_calls().is_empty());
    }

    #[derive(Default, Clone)]
    struct FlakyClient {
        calls: Arc<Mutex<Vec<Input>>>,
        errors: Arc<Mutex<usize>>,
        fail_keys: Arc<Mutex<usize>>,
    }

    impl FlakyClient {
        fn recorded_calls(&self) -> Vec<Input> {
            self.calls.lock().expect("mutex").clone()
        }
    }

    impl MozcClient for FlakyClient {
        fn call(&mut self, input: Input) -> Result<Output> {
            self.calls.lock().expect("mutex").push(input.clone());
            let mut fail_keys = self.fail_keys.lock().expect("mutex");
            if input.command_type == input_type::SEND_KEY && *fail_keys > 0 {
                *fail_keys -= 1;
                drop(fail_keys);
                return Err(anyhow!("broken pipe"));
            }
            drop(fail_keys);
            Ok(match input.command_type {
                input_type::CREATE_SESSION => Output {
                    id: Some(99),
                    ..Output::default()
                },
                input_type::SEND_KEY => {
                    consumed_output(Some(preedit(1, vec![segment("あ")])), None)
                }
                _ => Output::default(),
            })
        }

        fn on_error(&mut self) {
            *self.errors.lock().expect("mutex") += 1;
        }
    }

    #[test]
    fn ensure_ready_creates_the_session_lazily_and_only_once() {
        let fake = FakeClient::with_outputs(session_outputs());
        let calls = fake.clone();
        let mut engine = MozcEngine::with_client(Box::new(fake));
        assert!(
            calls.recorded_calls().is_empty(),
            "no Mozc I/O may happen before JP is selected"
        );

        assert!(engine.ensure_ready().is_ok());
        assert_eq!(engine.state(), EngineState::Idle);
        let recorded = calls.recorded_calls();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].command_type, input_type::CREATE_SESSION);
        assert_eq!(
            recorded[1].command.as_ref().expect("turn-on").command_type,
            session_command_type::TURN_ON_IME
        );

        assert!(engine.ensure_ready().is_ok());
        assert_eq!(
            calls.recorded_calls().len(),
            2,
            "an existing session must be reused"
        );
    }

    #[test]
    fn status_mode_drives_the_jp_watch_indicator() {
        let mut output = consumed_output(Some(preedit(1, vec![segment("あ")])), None);
        output.status = Some(Status {
            activated: Some(true),
            mode: Some(composition_mode::HALF_KATAKANA),
            comeback_mode: Some(composition_mode::HIRAGANA),
        });
        // The deprecated top-level mode must never win over status.mode.
        output.mode = Some(composition_mode::HIRAGANA);
        assert_eq!(parse_output(&output).mode, JpMode::HalfKatakana);

        for (value, expected) in [
            (composition_mode::DIRECT, JpMode::Direct),
            (composition_mode::HIRAGANA, JpMode::Hiragana),
            (composition_mode::FULL_KATAKANA, JpMode::FullKatakana),
            (composition_mode::HALF_ASCII, JpMode::HalfAscii),
            (composition_mode::FULL_ASCII, JpMode::FullAscii),
            (composition_mode::HALF_KATAKANA, JpMode::HalfKatakana),
        ] {
            let output = Output {
                status: Some(Status {
                    mode: Some(value),
                    ..Status::default()
                }),
                ..Output::default()
            };
            assert_eq!(parse_output(&output).mode, expected, "mode value {value}");
        }

        // Older servers may omit `status` entirely.
        let deprecated = Output {
            mode: Some(composition_mode::FULL_KATAKANA),
            ..Output::default()
        };
        assert_eq!(parse_output(&deprecated).mode, JpMode::FullKatakana);
        assert_eq!(parse_output(&Output::default()).mode, JpMode::Hiragana);
    }

    #[test]
    fn engine_exposes_the_last_reported_submode() {
        let mut outputs = session_outputs();
        let mut key_output = consumed_output(Some(preedit(1, vec![segment("カ")])), None);
        key_output.status = Some(Status {
            mode: Some(composition_mode::FULL_KATAKANA),
            ..Status::default()
        });
        outputs.push(key_output);
        let mut engine = MozcEngine::with_client(Box::new(FakeClient::with_outputs(outputs)));
        assert_eq!(engine.jp_mode(), JpMode::Hiragana);
        assert_eq!(
            engine.handle_key(event(true, 30, 0x6b, "k")),
            EngineAction::SetPreedit {
                text: "カ".to_string(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
        assert_eq!(engine.jp_mode(), JpMode::FullKatakana);

        // A later response without a status field must not reset the mode.
        engine.apply_output(&consumed_output(
            Some(preedit(2, vec![segment("カ"), segment("タ")])),
            None,
        ));
        assert_eq!(engine.jp_mode(), JpMode::FullKatakana);
    }

    #[test]
    fn deactivate_reverts_and_clears_an_unfinished_word() {
        let mut outputs = session_outputs();
        outputs.push(consumed_output(Some(preedit(1, vec![segment("き")])), None));
        let fake = FakeClient::with_outputs(outputs);
        let calls = fake.clone();
        let mut engine = MozcEngine::with_client(Box::new(fake));
        assert_eq!(
            engine.handle_key(event(true, 30, 0x6b, "k")),
            EngineAction::SetPreedit {
                text: "き".to_string(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );
        assert_eq!(engine.state(), EngineState::Composing);

        assert_eq!(
            engine.deactivate(),
            EngineAction::SetPreedit {
                text: String::new(),
                cursor_begin: 0,
                cursor_end: 0,
            }
        );
        assert_eq!(engine.state(), EngineState::Idle);
        assert!(engine.last_response().is_none());

        let recorded = calls.recorded_calls();
        assert_eq!(recorded.len(), 4, "REVERT must be sent to Mozc");
        let last = recorded.last().expect("revert call");
        assert_eq!(last.id, Some(77));
        assert_eq!(
            last.command.as_ref().expect("command").command_type,
            session_command_type::REVERT
        );

        // A second deactivate with no composition must be completely silent.
        assert_eq!(engine.deactivate(), EngineAction::Consume);
        assert_eq!(calls.recorded_calls().len(), 4);
    }

    #[test]
    fn deactivate_without_a_composition_never_touches_ipc() {
        let fake = FakeClient::with_outputs(Vec::new());
        let calls = fake.clone();
        let mut engine = MozcEngine::with_client(Box::new(fake));
        assert_eq!(engine.deactivate(), EngineAction::Consume);
        assert!(calls.recorded_calls().is_empty());
    }

    #[test]
    fn broken_pipe_recreates_the_session_and_retries_once() {
        let client = FlakyClient {
            fail_keys: Arc::new(Mutex::new(1)),
            ..FlakyClient::default()
        };
        let calls = client.clone();
        let errors = client.errors.clone();
        let mut engine = MozcEngine::with_client(Box::new(client));
        assert_eq!(
            engine.handle_key(event(true, 30, 0x6b, "k")),
            EngineAction::SetPreedit {
                text: "あ".to_string(),
                cursor_begin: 3,
                cursor_end: 3,
            }
        );

        let recorded = calls.recorded_calls();
        let types: Vec<i32> = recorded.iter().map(|input| input.command_type).collect();
        assert_eq!(
            types,
            vec![
                input_type::CREATE_SESSION,
                input_type::SEND_COMMAND,
                input_type::SEND_KEY,
                input_type::CREATE_SESSION,
                input_type::SEND_COMMAND,
                input_type::SEND_KEY,
            ],
            "reconnect must create a new session before the single retry"
        );
        assert_eq!(*errors.lock().expect("mutex"), 1, "on_error called once");
        assert_eq!(recorded[5].id, Some(99));
        assert_eq!(engine.state(), EngineState::Composing);
    }

    #[test]
    fn two_failures_stop_after_one_retry_and_pass_the_key_through() {
        let client = FlakyClient {
            fail_keys: Arc::new(Mutex::new(2)),
            ..FlakyClient::default()
        };
        let calls = client.clone();
        let mut engine = MozcEngine::with_client(Box::new(client));
        assert_eq!(
            engine.handle_key(event(true, 30, 0x6b, "k")),
            EngineAction::PassThrough,
            "no virtual-key down was injected, so the release must not be consumed"
        );
        let recorded = calls.recorded_calls();
        assert_eq!(
            recorded
                .iter()
                .filter(|input| input.command_type == input_type::SEND_KEY)
                .count(),
            2,
            "exactly one retry is allowed"
        );
        assert_eq!(
            engine.handle_key(event(false, 30, 0x6b, "k")),
            EngineAction::PassThrough
        );
    }
}
