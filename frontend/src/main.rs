use anyhow::Result;
use calloop::EventLoop;
use serde::Deserialize;
use calloop_wayland_source::WaylandSource;
use reji_engines::{InputEngine, Language};
use std::io::{Read, Write};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;
use calloop::channel::{self, Event as ChannelEvent, Sender};
use calloop::timer::{TimeoutAction, Timer};
use calloop::RegistrationToken;
use tracing::{debug, info, warn};

use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2, zwp_input_method_v2::ZwpInputMethodV2,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

use xkbcommon::xkb::{self, Context, Keymap, State as XkbState};

#[derive(Debug, Clone)]
struct RepeatState {
    keycode: u32,
    utf8: String,
    modifiers: reji_engines::Modifiers,
}

enum RepeatMsg {
    Start {
        delay: Duration,
        interval: Duration,
        generation: u64,
    },
    Stop,
}

// Niri event stream (niri-ipc 26.x). Window ids are u64 and app_id is
// optional: bracketless app windows legitimately report `null`.
#[derive(Debug, Deserialize)]
struct NiriWindow {
    id: u64,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    is_focused: bool,
}

/// `Option` fields default to `None` when missing; Niri always sends `id`,
/// so require the key to be present (missing `id` is a parse error).
fn required_option_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("window id must be u64 or null")),
        _ => Err(serde::de::Error::custom("window id must be u64 or null")),
    }
}

#[derive(Debug, Deserialize)]
enum NiriEvent {
    WindowsChanged { windows: Vec<NiriWindow> },
    WindowOpenedOrChanged { window: NiriWindow },
    WindowClosed { id: u64 },
    // The field is `id`, not `window_id`. None means no window has focus.
    WindowFocusChanged {
        #[serde(deserialize_with = "required_option_u64")]
        id: Option<u64>,
    },
    Other,
}

/// Parse a Niri event line. Unknown variants are valid JSON and are ignored;
/// malformed known variants are returned as errors so the caller can log them.
fn parse_niri_event(line: &str) -> Result<NiriEvent, String> {
    let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let name = value
        .as_object()
        .and_then(|obj| obj.keys().next().cloned())
        .ok_or_else(|| "event is not a JSON object".to_string())?;
    if matches!(
        name.as_str(),
        "WindowsChanged" | "WindowOpenedOrChanged" | "WindowClosed" | "WindowFocusChanged"
    ) {
        // The event carries only `id`; app_id is resolved from the local map.
        serde_json::from_value(value).map_err(|e| format!("{name}: {e}"))
    } else {
        Ok(NiriEvent::Other)
    }
}

const DIRECT_APPS: [&str; 5] = ["alacritty", "kitty", "foot", "wezterm", "ghostty"];

fn is_direct_app(app_id: Option<&str>) -> bool {
    app_id.is_some_and(|app| {
        let lower = app.to_ascii_lowercase();
        DIRECT_APPS.iter().any(|name| lower.contains(name))
    })
}

/// Content purposes that must bypass the engine (password/pin/terminal).
/// `normal` (0) must go through preedit in both EN and RU.
fn direct_from_purpose(purpose: u32) -> bool {
    matches!(purpose, 8 | 9 | 13)
}

fn compute_direct_mode(ipc_direct: bool, purpose: u32) -> bool {
    ipc_direct || direct_from_purpose(purpose)
}

fn focused_app_id(
    windows: &std::collections::HashMap<u64, Option<String>>,
    focused: Option<u64>,
) -> Option<String> {
    focused.and_then(|id| windows.get(&id).cloned()).flatten()
}

/// Apply one Niri event to local state and return the resolved focused app_id.
/// `WindowFocusChanged` carries only an id: the app_id always comes from `windows`.
fn apply_niri_event(
    event: NiriEvent,
    windows: &mut std::collections::HashMap<u64, Option<String>>,
    focused: &mut Option<u64>,
) -> Option<String> {
    match event {
        NiriEvent::WindowsChanged { windows: list } => {
            windows.clear();
            for window in list {
                if window.is_focused {
                    *focused = Some(window.id);
                }
                windows.insert(window.id, window.app_id);
            }
        }
        NiriEvent::WindowOpenedOrChanged { window } => {
            if window.is_focused {
                *focused = Some(window.id);
            }
            windows.insert(window.id, window.app_id);
        }
        NiriEvent::WindowClosed { id } => {
            windows.remove(&id);
            if *focused == Some(id) {
                *focused = None;
            }
        }
        NiriEvent::WindowFocusChanged { id } => {
            *focused = id;
        }
        NiriEvent::Other => {}
    }
    focused_app_id(windows, *focused)
}

fn user_dict_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".local/share/reji/user_dict.txt"))
}

/// Load the words the user explicitly kept (Esc / Shift+Space) at startup.
fn load_user_dictionary() {
    let Some(path) = user_dict_path() else {
        warn!("HOME is not set; user dictionary is disabled");
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let n = reji_engines::load_user_dictionary(&text);
            info!("loaded {} user dictionary words from {}", n, path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("failed to read {}: {}", path.display(), e),
    }
}

/// Persist a word the user committed without correction.
fn remember_user_word(word: &str) {
    let word = word.trim().to_lowercase();
    if word.is_empty() {
        return;
    }
    let Some(path) = user_dict_path() else {
        warn!("HOME is not set; cannot remember word '{}'", word);
        return;
    };
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing.lines().any(|line| line.trim() == word) {
            return;
        }
    }
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            warn!("failed to create {}: {}", parent.display(), e);
            return;
        }
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(e) = writeln!(file, "{}", word) {
                warn!("failed to write {}: {}", path.display(), e);
            } else {
                info!("remembered word '{}' in {}", word, path.display());
            }
        }
        Err(e) => warn!("failed to open {}: {}", path.display(), e),
    }
}

struct App {
    seat: Option<WlSeat>,
    input_method_manager: Option<ZwpInputMethodManagerV2>,
    input_method: Option<ZwpInputMethodV2>,
    keyboard_grab: Option<ZwpInputMethodKeyboardGrabV2>,
    vk_manager: Option<ZwpVirtualKeyboardManagerV1>,
    vk: Option<ZwpVirtualKeyboardV1>,
    serial: u32,
    running: bool,

    #[allow(dead_code)]
    xkb_context: Context,
    en_xkb: XkbState,
    ru_xkb: XkbState,

    lang: Language,
    engine: Box<dyn InputEngine>,

    mods_depressed: u32,
    mods_latched: u32,
    mods_locked: u32,
    group: u32,
    pressed_virtual_keys: std::collections::HashSet<u32>,
    is_direct_mode: Arc<AtomicBool>,
    content_purpose: u32,
    prev_direct: bool,

    repeat_rate: u32,
    repeat_delay: u32,
    repeat: Option<RepeatState>,
    repeat_token: Option<RegistrationToken>,
    repeat_tx: Sender<RepeatMsg>,
    repeat_generation: u64,
}

impl App {
    fn new(is_direct_mode: Arc<AtomicBool>, repeat_tx: Sender<RepeatMsg>) -> Result<Self> {
        let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
        let en_km =
            Keymap::new_from_names(&ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .ok_or_else(|| anyhow::anyhow!("failed to compile us keymap"))?;
        let ru_km =
            Keymap::new_from_names(&ctx, "", "", "ru", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .ok_or_else(|| anyhow::anyhow!("failed to compile ru keymap"))?;
        let en_state = XkbState::new(&en_km);
        let ru_state = XkbState::new(&ru_km);

        Ok(Self {
            seat: None,
            input_method_manager: None,
            input_method: None,
            keyboard_grab: None,
            vk_manager: None,
            vk: None,
            serial: 0,
            running: true,
            xkb_context: ctx,
            en_xkb: en_state,
            ru_xkb: ru_state,
            lang: Language::En,
            engine: reji_engines::make_engine(Language::En),
            mods_depressed: 0,
            mods_latched: 0,
            mods_locked: 0,
            group: 0,
            pressed_virtual_keys: std::collections::HashSet::new(),
            is_direct_mode,
            content_purpose: 0,
            prev_direct: false,
            repeat_rate: 25,
            repeat_delay: 400,
            repeat: None,
            repeat_token: None,
            repeat_tx,
            repeat_generation: 0,
        })
    }

    pub fn switch_language(&mut self) {
        self.bump_repeat();
        // Clear the visible preedit synchronously in the IPC callback; a new
        // engine alone would leave stale text on screen until the next key.
        if let Some(im) = &self.input_method {
            im.set_preedit_string(String::new(), 0, 0);
            im.commit(self.serial);
        }
        self.lang = self.lang.next();
        self.engine = reji_engines::make_engine(self.lang);
        info!("switched language to {}", self.lang.as_str());
    }

    fn bump_repeat(&mut self) {
        self.repeat_generation = self.repeat_generation.wrapping_add(1);
        self.repeat = None;
        if self.repeat_token.is_some() {
            let _ = self.repeat_tx.send(RepeatMsg::Stop);
            self.repeat_token = None;
        }
    }

    pub fn stop_repeat(&mut self) {
        self.bump_repeat();
    }

    fn apply_action(
        &mut self,
        action: reji_engines::EngineAction,
        time: u32,
        key: u32,
        st: u32,
    ) -> bool {
        match action {
            reji_engines::EngineAction::Commit(s) => {
                if let Some(im) = &self.input_method {
                    im.set_preedit_string(String::new(), 0, 0);
                    im.commit_string(s);
                    im.commit(self.serial);
                }
                false
            }
            reji_engines::EngineAction::CommitAndRemember(s) => {
                if let Some(im) = &self.input_method {
                    im.set_preedit_string(String::new(), 0, 0);
                    im.commit_string(s.clone());
                    im.commit(self.serial);
                }
                remember_user_word(&s);
                false
            }
            reji_engines::EngineAction::CommitAndForward(s) => {
                if let Some(im) = &self.input_method {
                    im.set_preedit_string(String::new(), 0, 0);
                    im.commit_string(s);
                    im.commit(self.serial);
                }
                if let Some(vk) = &self.vk {
                    vk.key(time, key, st);
                }
                if st == 1 {
                    self.pressed_virtual_keys.insert(key);
                } else {
                    self.pressed_virtual_keys.remove(&key);
                }
                true
            }
            reji_engines::EngineAction::SetPreedit {
                text,
                cursor_begin,
                cursor_end,
            } => {
                if let Some(im) = &self.input_method {
                    im.set_preedit_string(text, cursor_begin, cursor_end);
                    im.commit(self.serial);
                }
                false
            }
            reji_engines::EngineAction::Forward | reji_engines::EngineAction::PassThrough => {
                if let Some(vk) = &self.vk {
                    vk.key(time, key, st);
                }
                if st == 1 {
                    self.pressed_virtual_keys.insert(key);
                } else {
                    self.pressed_virtual_keys.remove(&key);
                }
                true
            }
            reji_engines::EngineAction::Consume => false,
        }
    }

    fn repeat_fire(&mut self, keycode: u32) {
        let state = match self.repeat.as_ref() {
            Some(r) if r.keycode == keycode => r.clone(),
            _ => return,
        };
        let ev = reji_engines::KeyEvent {
            pressed: true,
            keycode: state.keycode,
            keysym: 0,
            utf8: state.utf8.clone(),
            modifiers: state.modifiers,
        };
        let action = self.engine.handle_key(ev);
        let _ = self.apply_action(action, 0, state.keycode, 1);
    }

    fn is_modifier_key(&self, keycode: u32) -> bool {
        let sym: u32 = match self.lang {
            Language::En => self.en_xkb.key_get_one_sym(xkb::Keycode::new(keycode + 8)).into(),
            Language::Ru => self.ru_xkb.key_get_one_sym(xkb::Keycode::new(keycode + 8)).into(),
            Language::Jp => self.en_xkb.key_get_one_sym(xkb::Keycode::new(keycode + 8)).into(),
        };
        matches!(
            sym,
            xkb::keysyms::KEY_Shift_L
                | xkb::keysyms::KEY_Shift_R
                | xkb::keysyms::KEY_Control_L
                | xkb::keysyms::KEY_Control_R
                | xkb::keysyms::KEY_Alt_L
                | xkb::keysyms::KEY_Alt_R
                | xkb::keysyms::KEY_Super_L
                | xkb::keysyms::KEY_Super_R
                | xkb::keysyms::KEY_ISO_Level3_Shift
                | xkb::keysyms::KEY_Caps_Lock
        )
    }
}

// WlRegistry dispatch (no-op)
impl
    Dispatch<
        wayland_client::protocol::wl_registry::WlRegistry,
        wayland_client::globals::GlobalListContents,
    > for App
{
    fn event(
        _state: &mut Self,
        _proxy: &wayland_client::protocol::wl_registry::WlRegistry,
        _event: wayland_client::protocol::wl_registry::Event,
        _udata: &wayland_client::globals::GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// WlSeat dispatch (no-op)
impl Dispatch<WlSeat, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &WlSeat,
        _event: <WlSeat as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// ZwpInputMethodManagerV2 dispatch (no events)
impl Dispatch<ZwpInputMethodManagerV2, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpInputMethodManagerV2,
        _event: <ZwpInputMethodManagerV2 as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// ZwpVirtualKeyboardManagerV1 dispatch (no events)
impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardManagerV1,
        _event: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// ZwpVirtualKeyboardV1 dispatch (no events)
impl Dispatch<ZwpVirtualKeyboardV1, ()> for App {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardV1,
        _event: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

// ZwpInputMethodV2 dispatch
impl Dispatch<ZwpInputMethodV2, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &ZwpInputMethodV2,
        event: <ZwpInputMethodV2 as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::Event;
        match event {
            Event::Activate => {
                info!("input method activate (lang={})", state.lang.as_str());
                state.engine.reset();
                if state.keyboard_grab.is_none() {
                    let grab = proxy.grab_keyboard(qh, ());
                    state.keyboard_grab = Some(grab);
                }
                if state.vk.is_none() {
                    if let (Some(mgr), Some(seat)) = (&state.vk_manager, &state.seat) {
                        let vk = mgr.create_virtual_keyboard(seat, qh, ());
                        state.vk = Some(vk);
                    }
                }
            }
            Event::Deactivate => {
                info!("input method deactivate");
                if let Some(vk) = &state.vk {
                    for &k in &state.pressed_virtual_keys {
                        vk.key(0, k, 0);
                    }
                }
                state.pressed_virtual_keys.clear();
                state.stop_repeat();
                state.content_purpose = 0;
                state.prev_direct = false;
                state.engine.set_direct_mode(state.is_direct_mode.load(Ordering::Relaxed));
                if let Some(grab) = state.keyboard_grab.take() {
                    grab.release();
                }
            }
            Event::Done => {
                state.serial = state.serial.wrapping_add(1);
                debug!("done serial={}", state.serial);
            }
            Event::SurroundingText { .. } => {}
            Event::TextChangeCause { .. } => {}
            Event::ContentType { hint: _, purpose } => {
                let p: u32 = purpose.into();
                state.content_purpose = p;
                info!("content type purpose raw={} direct={}", p, direct_from_purpose(p));
            }
            Event::Unavailable => {
                warn!("input method unavailable");
                state.running = false;
            }
            _ => {}
        }
    }
}

// ZwpInputMethodKeyboardGrabV2 dispatch
impl Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for App {
    fn event(
        state: &mut Self,
        _proxy: &ZwpInputMethodKeyboardGrabV2,
        event: <ZwpInputMethodKeyboardGrabV2 as wayland_client::Proxy>::Event,
        _udata: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_keyboard_grab_v2::Event as GrabEvent;
        match event {
            GrabEvent::Keymap { format, fd, size } => {
                debug!("grab keymap format={:?} size={}", format, size);
                if let Some(vk) = &state.vk {
                    let fmt: u32 = format.into();
                    vk.keymap(fmt, fd.as_fd(), size);
                }
            }
            GrabEvent::Key {
                serial: _,
                time,
                key,
                state: key_state,
            } => {
                let st: u32 = key_state.into();
                let pressed = st == 1;

                // Every key transition invalidates any pending repeat tick.
                state.bump_repeat();

                // If this key was previously forwarded as pressed, unconditionally
                // forward the release (and any paired event) regardless of modifiers.
                if !pressed && state.pressed_virtual_keys.remove(&key) {
                    if let Some(vk) = &state.vk {
                        vk.key(time, key, st);
                    }
                    return;
                }

                let mods_active = state.mods_depressed | state.mods_latched | state.mods_locked;
                let ctrl = mods_active & 4 != 0;
                let alt = mods_active & 8 != 0;
                let superk = mods_active & 64 != 0;

                // Modifier bypass: forward directly in latin/physical mapping.
                if ctrl || alt || superk {
                    let st: u32 = key_state.into();
                    if let Some(vk) = &state.vk {
                        vk.key(time, key, st);
                    }
                    if st == 1 {
                        state.pressed_virtual_keys.insert(key);
                    } else {
                        state.pressed_virtual_keys.remove(&key);
                    }
                    return;
                }

                let xkb_keycode = key + 8;

                let utf8 = match state.lang {
                    Language::En => state.en_xkb.key_get_utf8(xkb::Keycode::new(xkb_keycode)),
                    Language::Ru => state.ru_xkb.key_get_utf8(xkb::Keycode::new(xkb_keycode)),
                    Language::Jp => state.en_xkb.key_get_utf8(xkb::Keycode::new(xkb_keycode)),
                };

                let kd = if pressed {
                    xkb::KeyDirection::Down
                } else {
                    xkb::KeyDirection::Up
                };
                match state.lang {
                    Language::En => {
                        state.en_xkb.update_key(xkb::Keycode::new(xkb_keycode), kd);
                    }
                    Language::Ru => {
                        state.ru_xkb.update_key(xkb::Keycode::new(xkb_keycode), kd);
                    }
                    Language::Jp => {
                        state.en_xkb.update_key(xkb::Keycode::new(xkb_keycode), kd);
                    }
                }

                // Direct mode comes from the focused Niri app (terminals) or
                // from sensitive/terminal content. Browser normal text (0)
                // always stays in the preedit path for both EN and RU.
                let ipc_direct = state.is_direct_mode.load(Ordering::Relaxed);
                let direct = compute_direct_mode(ipc_direct, state.content_purpose);
                if direct != state.prev_direct {
                    info!(
                        "input path: {} (niri_direct={}, purpose={})",
                        if direct { "direct" } else { "preedit" },
                        ipc_direct,
                        state.content_purpose
                    );
                }
                if direct && !state.prev_direct {
                    // Flush uncommitted preedit.
                    let fa = state.engine.flush_preedit();
                    match fa {
                        reji_engines::EngineAction::Commit(s)
                        | reji_engines::EngineAction::CommitAndRemember(s)
                        | reji_engines::EngineAction::CommitAndForward(s) => {
                            if let Some(im) = &state.input_method {
                                im.set_preedit_string(String::new(), 0, 0);
                                im.commit_string(s);
                                im.commit(state.serial);
                            }
                        }
                        _ => {}
                    }
                }
                state.prev_direct = direct;
                state.engine.set_direct_mode(direct);

                let modifiers = reji_engines::Modifiers {
                    ctrl,
                    alt,
                    super_key: superk,
                    shift: mods_active & 1 != 0,
                };
                let ev = reji_engines::KeyEvent {
                    pressed,
                    keycode: key,
                    keysym: 0,
                    utf8: utf8.clone(),
                    modifiers,
                };
                let action = state.engine.handle_key(ev);
                let handled_for_repeat = matches!(
                    action,
                    reji_engines::EngineAction::Commit(_)
                        | reji_engines::EngineAction::SetPreedit { .. }
                );
                let forwarded_to_vk = state.apply_action(action, time, key, st);

                // Start auto-repeat for engine-handled printable keys.
                if pressed
                    && handled_for_repeat
                    && !forwarded_to_vk
                    && state.repeat_rate > 0
                    && !state.is_modifier_key(key)
                {
                    state.repeat = Some(RepeatState {
                        keycode: key,
                        utf8: utf8.clone(),
                        modifiers,
                    });
                    let interval_ms = 1000u64 / state.repeat_rate as u64;
                    let _ = state.repeat_tx.send(RepeatMsg::Start {
                        delay: Duration::from_millis(state.repeat_delay as u64),
                        interval: Duration::from_millis(interval_ms),
                        generation: state.repeat_generation,
                    });
                }
            }
            GrabEvent::Modifiers {
                serial: _,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                state.mods_depressed = mods_depressed;
                state.mods_latched = mods_latched;
                state.mods_locked = mods_locked;
                state.group = group;
                state
                    .en_xkb
                    .update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, 0);
                state
                    .ru_xkb
                    .update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, 0);
                if let Some(vk) = &state.vk {
                    vk.modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            GrabEvent::RepeatInfo { rate, delay } => {
                // Protocol order: rate (chars/sec), then delay (ms).
                state.repeat_rate = if rate <= 0 { 0 } else { rate as u32 };
                state.repeat_delay = if delay <= 0 { 400 } else { delay as u32 };
                if rate <= 0 {
                    state.bump_repeat();
                }
                info!(
                    "repeat_info: rate={} chars/s, delay={} ms",
                    state.repeat_rate, state.repeat_delay
                );
            }
            _ => {}
        }
    }
}

fn socket_path() -> std::path::PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    std::path::PathBuf::from(base).join("reji.sock")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args: Vec<String> = std::env::args().collect();
    let sp = socket_path();

    if args.len() > 1 {
        match args[1].as_str() {
            "switch" => {
                let mut stream = UnixStream::connect(&sp)?;
                stream.write_all(b"switch\n")?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap_or(0);
                print!("{}", String::from_utf8_lossy(&buf[..n]));
                return Ok(());
            }
            "status" => {
                let mut stream = UnixStream::connect(&sp)?;
                stream.write_all(b"status\n")?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap_or(0);
                print!("{}", String::from_utf8_lossy(&buf[..n]));
                return Ok(());
            }
            other => {
                eprintln!("unknown command: {other}");
                return Ok(());
            }
        }
    }

    // daemon mode
    let _ = std::fs::remove_file(&sp);
    let listener = UnixListener::bind(&sp)?;
    listener.set_nonblocking(true)?;

    let conn =
        Connection::connect_to_env().map_err(|e| anyhow::anyhow!("connect to wayland: {e}"))?;
    let (globals, event_queue) =
        registry_queue_init(&conn).map_err(|e| anyhow::anyhow!("registry: {e}"))?;
    let qh = event_queue.handle();

    // Niri IPC thread: track focused app_id for direct mode.
    let is_direct_mode = Arc::new(AtomicBool::new(false));
    let is_direct_clone = is_direct_mode.clone();
    info!("Niri IPC: starting event stream thread");
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let socket_path = std::env::var("NIRI_SOCKET").unwrap_or_default();
        if socket_path.is_empty() {
            warn!("Niri IPC: NIRI_SOCKET is not set, direct mode stays disabled");
            return;
        }
        info!("Niri IPC: connecting to {}", socket_path);
        let stream = match UnixStream::connect(&socket_path) {
            Ok(s) => {
                info!("Niri IPC: connected to {}", socket_path);
                s
            }
            Err(e) => {
                warn!("Niri IPC: failed to connect to {}: {}", socket_path, e);
                return;
            }
        };
        match stream.try_clone() {
            Ok(mut writer) => match writer.write_all(b"{\"EventStream\":null}\n") {
                Ok(()) => info!("Niri IPC: subscribed to EventStream"),
                Err(e) => warn!("Niri IPC: EventStream request failed: {}", e),
            },
            Err(e) => warn!("Niri IPC: failed to clone socket for writing: {}", e),
        }

        let reader = BufReader::new(stream);
        let mut windows: std::collections::HashMap<u64, Option<String>> =
            std::collections::HashMap::new();
        let mut focused: Option<u64> = None;
        let mut current_app_id: Option<Option<String>> = None;
        let mut current_direct = false;

        for line in reader.lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    warn!("Niri IPC: read error: {}", e);
                    break;
                }
            };
            let event = match parse_niri_event(&line) {
                Ok(event) => event,
                Err(e) => {
                    let preview: String = line.chars().take(200).collect();
                    warn!("Niri IPC: JSON parse error: {}; line: {}", e, preview);
                    continue;
                }
            };
            let app_id = apply_niri_event(event, &mut windows, &mut focused);

            if current_app_id.as_ref() != Some(&app_id) {
                info!("Niri IPC: app_id {:?} -> {:?}", current_app_id, app_id);
                current_app_id = Some(app_id.clone());
            }
            let direct = is_direct_app(app_id.as_deref());
            if direct != current_direct {
                info!("Niri IPC: is_direct_mode {} -> {}", current_direct, direct);
                current_direct = direct;
                is_direct_clone.store(direct, Ordering::Relaxed);
            }
        }
        warn!("Niri IPC: event stream ended");
    });

    let (repeat_tx, repeat_channel) = channel::channel::<RepeatMsg>();
    let mut app = App::new(is_direct_mode.clone(), repeat_tx)?;

    // bind managers
    if let Ok(m) = globals.bind::<ZwpInputMethodManagerV2, _, _>(&qh, 1..=1, ()) {
        app.input_method_manager = Some(m);
    } else {
        warn!("input method manager not available");
    }
    if let Ok(m) = globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ()) {
        app.vk_manager = Some(m);
    } else {
        warn!("virtual keyboard manager not available");
    }

    // bind first seat
    let seat_global = globals
        .contents()
        .clone_list()
        .into_iter()
        .find(|g| g.interface == "wl_seat");
    if let Some(sg) = seat_global {
        let seat: WlSeat = globals.registry().bind(sg.name, sg.version.min(9), &qh, ());
        app.seat = Some(seat);
    }

    // create input method for seat
    if let (Some(mgr), Some(seat)) = (&app.input_method_manager, &app.seat) {
        let im = mgr.get_input_method(seat, &qh, ());
        app.input_method = Some(im);
    }

    load_user_dictionary();
    reji_engines::log_dictionary_sizes();
    info!("reji daemon started (socket {})", sp.display());

    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;
    let handle = event_loop.handle();

    // Repeat command channel.
    let repeat_handle = handle.clone();
    handle
        .insert_source(repeat_channel, move |msg, _, app| {
            match msg {
                ChannelEvent::Msg(RepeatMsg::Start {
                    delay,
                    interval,
                    generation,
                }) => {
                    if let Some(tok) = app.repeat_token.take() {
                        repeat_handle.remove(tok);
                    }
                    // Strictly schedule the first repeat at now + delay.
                    let deadline = std::time::Instant::now() + delay;
                    let timer = Timer::from_deadline(deadline);
                    match repeat_handle.insert_source(timer, move |_, _, app| {
                        if app.repeat_generation != generation {
                            return TimeoutAction::Drop;
                        }
                        let keycode = match app.repeat.as_ref() {
                            Some(r) => r.keycode,
                            None => return TimeoutAction::Drop,
                        };
                        app.repeat_fire(keycode);
                        TimeoutAction::ToDuration(interval)
                    }) {
                        Ok(tok) => app.repeat_token = Some(tok),
                        Err(e) => warn!("failed to insert repeat timer: {e}"),
                    }
                }
                ChannelEvent::Msg(RepeatMsg::Stop) => {
                    if let Some(tok) = app.repeat_token.take() {
                        repeat_handle.remove(tok);
                    }
                    app.repeat = None;
                }
                ChannelEvent::Closed => {}
            }
        })
        .map_err(|e| anyhow::anyhow!("insert repeat channel: {e}"))?;

    let wayland_source = WaylandSource::new(conn, event_queue);
    wayland_source
        .insert(handle.clone())
        .map_err(|e| anyhow::anyhow!("insert wayland source: {e}"))?;

    let socket_source =
        calloop::generic::Generic::new(listener, calloop::Interest::READ, calloop::Mode::Level);
    handle
        .insert_source(socket_source, |_, listener, app| {
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 256];
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if buf.contains(&b'\n') {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let cmd = String::from_utf8_lossy(&buf);
                        let cmd = cmd.trim();
                        if cmd == "switch" {
                            app.switch_language();
                            let _ = stream.write_all(b"ok\n");
                        } else if cmd == "status" {
                            let _ = write!(stream, "{}\n", app.lang.as_str());
                        } else {
                            let _ = stream.write_all(b"unknown\n");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        warn!("accept error: {e}");
                        break;
                    }
                }
            }
            Ok(calloop::PostAction::Continue)
        })
        .map_err(|e| anyhow::anyhow!("insert socket source: {e}"))?;

    while app.running {
        if let Err(e) = event_loop.dispatch(None, &mut app) {
            warn!("event loop error: {:#}", e);
            break;
        }
    }

    let _ = std::fs::remove_file(&sp);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(json: &str) -> NiriEvent {
        parse_niri_event(json).expect("valid Niri event")
    }

    #[test]
    fn focus_changed_resolves_app_id_from_window_map() {
        let mut windows = std::collections::HashMap::new();
        windows.insert(42, Some("Alacritty".to_string()));
        windows.insert(7, Some("org.chromium.Chromium".to_string()));
        let mut focused = None;

        // The event itself has no app_id; it must come from the map.
        let app = apply_niri_event(
            event(r#"{"WindowFocusChanged":{"id":7}}"#),
            &mut windows,
            &mut focused,
        );
        assert_eq!(focused, Some(7));
        assert_eq!(app.as_deref(), Some("org.chromium.Chromium"));
        assert!(!is_direct_app(app.as_deref()));

        let app = apply_niri_event(
            event(r#"{"WindowFocusChanged":{"id":42}}"#),
            &mut windows,
            &mut focused,
        );
        assert_eq!(app.as_deref(), Some("Alacritty"));
        assert!(is_direct_app(app.as_deref()));
    }

    #[test]
    fn null_app_id_and_unfocus_are_handled() {
        let mut windows = std::collections::HashMap::new();
        windows.insert(3, None);
        let mut focused = Some(3);
        let app = apply_niri_event(
            event(r#"{"WindowFocusChanged":{"id":3}}"#),
            &mut windows,
            &mut focused,
        );
        assert_eq!(app, None);
        assert!(!is_direct_app(app.as_deref()));

        let app = apply_niri_event(
            event(r#"{"WindowFocusChanged":{"id":null}}"#),
            &mut windows,
            &mut focused,
        );
        assert_eq!(focused, None);
        assert_eq!(app, None);
    }

    #[test]
    fn unknown_niri_events_do_not_break_the_stream() {
        let mut windows = std::collections::HashMap::new();
        windows.insert(1, Some("foot".to_string()));
        let mut focused = None;
        let app = apply_niri_event(
            event(r#"{"WorkspacesChanged":{"workspaces":[]}}"#),
            &mut windows,
            &mut focused,
        );
        assert_eq!(app, None);
        assert!(windows.contains_key(&1));
    }

    #[test]
    fn malformed_known_event_is_reported() {
        // Old code looked for `window_id`; a malformed focus event must be
        // surfaced as a parse error instead of silently changing nothing.
        let err = parse_niri_event(r#"{"WindowFocusChanged":{"window_id":7}}"#)
            .expect_err("malformed event must fail");
        assert!(err.contains("WindowFocusChanged"));
    }

    #[test]
    fn normal_content_never_forces_direct_mode() {
        assert!(!direct_from_purpose(0)); // normal (browser)
        assert!(!direct_from_purpose(1)); // alpha
        assert!(direct_from_purpose(8)); // password
        assert!(direct_from_purpose(9)); // pin
        assert!(direct_from_purpose(13)); // terminal

        // Browser: raw=0 with no terminal app -> preedit for EN and RU.
        assert!(!compute_direct_mode(false, 0));
        // Terminal app or terminal purpose -> direct.
        assert!(compute_direct_mode(true, 0));
        assert!(compute_direct_mode(false, 13));
    }
}
