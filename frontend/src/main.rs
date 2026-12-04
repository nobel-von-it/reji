use anyhow::Result;
use calloop::EventLoop;
use calloop::RegistrationToken;
use calloop::channel::{self, Event as ChannelEvent, Sender};
use calloop::timer::{TimeoutAction, Timer};
use calloop_wayland_source::WaylandSource;
use reji_engines::{InputEngine, JpMode, Language, Modifiers, MruSwitcher};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::ContentPurpose;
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
    keysym: u32,
    utf8: String,
    modifiers: Modifiers,
}

enum RepeatMsg {
    Start {
        delay: Duration,
        interval: Duration,
        generation: u64,
    },
    Stop,
}

/// Modifier bits from `zwp_input_method_keyboard_grab_v2.modifiers`.
/// Shift=1, Ctrl=4, Alt=8, Super=64 (xkb modifier indices).
fn modifiers_from_bits(bits: u32) -> Modifiers {
    Modifiers {
        ctrl: bits & 4 != 0,
        alt: bits & 8 != 0,
        super_key: bits & 64 != 0,
        shift: bits & 1 != 0,
    }
}

/// Ctrl/Alt/Super must never be interpreted as text: the physical key goes
/// straight to the virtual keyboard so application hotkeys keep working.
fn has_bypass_modifier(modifiers: Modifiers) -> bool {
    modifiers.ctrl || modifiers.alt || modifiers.super_key
}

/// `zwp_text_input_v3.content_purpose` values for password and PIN fields.
/// Unknown future values with these numbers are treated the same way.
fn is_password_purpose(value: u32) -> bool {
    matches!(value, 8 | 9)
}

/// Waybar `custom/reji` payload. JP shows the current Mozc composition
/// submode instead of the generic language name.
fn waybar_json(lang: Language, jp_mode: JpMode) -> String {
    if lang == Language::Jp {
        return format!(
            r#"{{"text": "{}", "alt": "jp", "class": "jp", "tooltip": "{}"}}"#,
            jp_mode.text(),
            jp_mode.tooltip()
        );
    }
    format!(
        r#"{{"text": "{}", "alt": "{}", "class": "{}"}}"#,
        lang.waybar_text(),
        lang.as_str(),
        lang.as_str()
    )
}

/// Write one newline-terminated update to a subscriber.
fn write_update(stream: &mut UnixStream, lang: Language, jp_mode: JpMode) -> std::io::Result<()> {
    writeln!(stream, "{}", waybar_json(lang, jp_mode))
}

/// Long-lived `reji watch` clients. Updates are tiny and writes are
/// non-blocking, so a stuck subscriber can never stall the Wayland loop.
#[derive(Default)]
struct Watchers {
    clients: Vec<UnixStream>,
}

impl Watchers {
    fn new() -> Self {
        Self::default()
    }

    /// Send the current state immediately, then keep the connection open.
    fn add(&mut self, mut stream: UnixStream, lang: Language, jp_mode: JpMode) {
        if write_update(&mut stream, lang, jp_mode).is_ok() {
            let _ = stream.set_nonblocking(true);
            self.clients.push(stream);
        }
    }

    /// Broadcast a language or JP submode change; disconnected clients are
    /// dropped quietly.
    fn broadcast(&mut self, lang: Language, jp_mode: JpMode) {
        self.clients.retain_mut(|stream| {
            if write_update(stream, lang, jp_mode).is_ok() {
                true
            } else {
                debug!("dropping disconnected watch client");
                false
            }
        });
    }
}

/// Pull one complete line from a buffer, leaving partial UTF-8 for the next
/// read. Waybar receives one JSON object per line.
fn take_line(pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    let pos = pending.iter().position(|&b| b == b'\n')?;
    let mut line: Vec<u8> = pending.drain(..=pos).collect();
    line.pop(); // '\n'
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Some(line)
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

    /// MRU order, current cycle position and switch series timestamp.
    mru: MruSwitcher,
    engine: Box<dyn InputEngine>,
    watchers: Watchers,
    /// Language to restore when a password/PIN field loses focus. `Some(_)`
    /// also means the effective language is temporarily forced to EN.
    saved_lang_before_password: Option<Language>,
    /// Last JP composition mode sent to `watch` subscribers.
    jp_mode: JpMode,

    mods_depressed: u32,
    mods_latched: u32,
    mods_locked: u32,
    group: u32,
    /// Keys whose press was forwarded to the virtual keyboard. Their release
    /// must be forwarded too, even if modifiers changed in between.
    pressed_virtual_keys: HashSet<u32>,

    repeat_rate: u32,
    repeat_delay: u32,
    repeat: Option<RepeatState>,
    repeat_token: Option<RegistrationToken>,
    repeat_tx: Sender<RepeatMsg>,
    repeat_generation: u64,
}

impl App {
    fn new(repeat_tx: Sender<RepeatMsg>) -> Result<Self> {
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
            mru: MruSwitcher::new(),
            engine: reji_engines::make_engine(Language::En),
            watchers: Watchers::new(),
            saved_lang_before_password: None,
            jp_mode: JpMode::default(),
            mods_depressed: 0,
            mods_latched: 0,
            mods_locked: 0,
            group: 0,
            pressed_virtual_keys: HashSet::new(),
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
        if self.saved_lang_before_password.is_some() {
            // Password fields are always EN; keep the saved language intact.
            debug!("switch ignored while a password field is focused");
            return;
        }
        let previous = self.mru.current();
        let next = self.mru.handle_switch(Instant::now());
        self.apply_language_change(previous, next);
        info!(
            "switched language to {} (mru: {:?})",
            self.mru.current().as_str(),
            self.mru.order()
        );
    }

    /// Apply an MRU change: swap the engine only when the effective language
    /// actually changed, then notify watchers of the current state.
    fn apply_language_change(&mut self, previous: Language, next: Language) {
        if next != previous {
            // Flush JP preedit while the old engine is still installed.
            let flush = self.engine.flush_preedit();
            let _ = self.apply_action(flush, 0, 0, 0);
            self.engine = reji_engines::make_engine(next);
            // JP starts its Mozc connection here, on first selection only.
            if let Err(e) = self.engine.ensure_ready() {
                warn!("failed to prepare {} engine: {e:#}", next.as_str());
            }
        }
        self.jp_mode = self.engine.jp_mode();
        self.watchers.broadcast(self.mru.current(), self.jp_mode);
    }

    /// Select a language explicitly; `promote` moves it to MRU index 0.
    fn select_language(&mut self, lang: Language, promote: bool) {
        self.bump_repeat();
        let previous = self.mru.current();
        self.mru.select(lang, promote);
        self.apply_language_change(previous, self.mru.current());
    }

    /// `reji set <en|ru|jp>`: explicit choice, promoted in MRU.
    pub fn set_language(&mut self, lang: Language) {
        // An explicit choice overrides a temporary password-field EN.
        self.saved_lang_before_password = None;
        self.select_language(lang, true);
        info!(
            "set language to {} (mru: {:?})",
            lang.as_str(),
            self.mru.order()
        );
    }

    fn enter_password_field(&mut self) {
        if self.saved_lang_before_password.is_some() {
            return;
        }
        let saved = self.mru.current();
        info!("password/pin field: forcing EN (saved {})", saved.as_str());
        self.saved_lang_before_password = Some(saved);
        // MRU order stays exactly as it was; only the effective position moves.
        self.select_language(Language::En, false);
    }

    fn leave_password_field(&mut self) {
        if let Some(saved) = self.saved_lang_before_password.take() {
            info!("password/pin field left: restoring {}", saved.as_str());
            self.select_language(saved, false);
        }
    }

    /// Push a changed Mozc composition mode to `watch` subscribers.
    fn sync_jp_mode(&mut self) {
        let mode = self.engine.jp_mode();
        if mode != self.jp_mode {
            self.jp_mode = mode;
            self.watchers.broadcast(self.mru.current(), mode);
        }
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

    /// Only the JP engine ever produces preedit; drop it before committing a
    /// candidate. EN/RU never touch this protocol request.
    fn clear_preedit(&self) {
        if self.mru.current() == Language::Jp
            && let Some(im) = &self.input_method
        {
            im.set_preedit_string(String::new(), 0, 0);
        }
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
                self.clear_preedit();
                if let Some(im) = &self.input_method {
                    im.commit_string(s);
                    im.commit(self.serial);
                }
                false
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
            reji_engines::EngineAction::CommitAndSetPreedit {
                text,
                preedit,
                cursor_begin,
                cursor_end,
            } => {
                if let Some(im) = &self.input_method {
                    im.commit_string(text);
                    im.set_preedit_string(preedit, cursor_begin, cursor_end);
                    im.commit(self.serial);
                }
                false
            }
            reji_engines::EngineAction::PassThrough => {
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
            keysym: state.keysym,
            utf8: state.utf8.clone(),
            modifiers: state.modifiers,
        };
        let action = self.engine.handle_key(ev);
        // A repeat is only started for IME-handled presses. If the engine
        // later fails (e.g. Mozc IPC goes down), never inject a virtual-key
        // press that has no matching release.
        if matches!(action, reji_engines::EngineAction::PassThrough) {
            warn!("IME repeat for keycode {} was not handled", state.keycode);
            return;
        }
        let _ = self.apply_action(action, 0, state.keycode, 1);
        self.sync_jp_mode();
    }

    fn is_modifier_key(&self, keycode: u32) -> bool {
        let sym: u32 = match self.mru.current() {
            Language::En => self
                .en_xkb
                .key_get_one_sym(xkb::Keycode::new(keycode + 8))
                .into(),
            Language::Ru => self
                .ru_xkb
                .key_get_one_sym(xkb::Keycode::new(keycode + 8))
                .into(),
            Language::Jp => self
                .en_xkb
                .key_get_one_sym(xkb::Keycode::new(keycode + 8))
                .into(),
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
                info!(
                    "input method activate (lang={})",
                    state.mru.current().as_str()
                );
                // Activate resets pending preedit/commit state in the compositor.
                state.engine.reset();
                if state.keyboard_grab.is_none() {
                    let grab = proxy.grab_keyboard(qh, ());
                    state.keyboard_grab = Some(grab);
                }
                if state.vk.is_none()
                    && let (Some(mgr), Some(seat)) = (&state.vk_manager, &state.seat)
                {
                    let vk = mgr.create_virtual_keyboard(seat, qh, ());
                    state.vk = Some(vk);
                }
            }
            Event::Deactivate => {
                info!("input method deactivate");
                state.leave_password_field();
                // JP must revert an unfinished word before focus moves away.
                let clear = state.engine.deactivate();
                let _ = state.apply_action(clear, 0, 0, 0);
                if let Some(vk) = &state.vk {
                    for &k in &state.pressed_virtual_keys {
                        vk.key(0, k, 0);
                    }
                }
                state.pressed_virtual_keys.clear();
                state.stop_repeat();
                if let Some(grab) = state.keyboard_grab.take() {
                    grab.release();
                }
            }
            Event::ContentType { hint: _, purpose } => {
                // Only password/PIN fields change behaviour: typing there must
                // be plain latin input regardless of current or MRU language.
                let password = match purpose {
                    WEnum::Value(ContentPurpose::Password | ContentPurpose::Pin) => true,
                    WEnum::Value(_) => false,
                    WEnum::Unknown(value) => is_password_purpose(value),
                };
                if password {
                    state.enter_password_field();
                } else {
                    state.leave_password_field();
                }
            }
            Event::Done => {
                state.serial = state.serial.wrapping_add(1);
                debug!("done serial={}", state.serial);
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

                // If this key was previously forwarded as pressed, release it
                // on the virtual keyboard regardless of the current modifiers.
                if !pressed && state.pressed_virtual_keys.remove(&key) {
                    if let Some(vk) = &state.vk {
                        vk.key(time, key, st);
                    }
                    return;
                }

                let mods_active = state.mods_depressed | state.mods_latched | state.mods_locked;
                let modifiers = modifiers_from_bits(mods_active);

                // Modifier bypass: forward directly in latin/physical mapping.
                if has_bypass_modifier(modifiers) {
                    // A hotkey press ends the switch series but never commits
                    // an MRU choice (no text was typed).
                    if pressed {
                        state.mru.note_key_press("");
                    }
                    if let Some(vk) = &state.vk {
                        vk.key(time, key, st);
                    }
                    if pressed {
                        state.pressed_virtual_keys.insert(key);
                    } else {
                        state.pressed_virtual_keys.remove(&key);
                    }
                    return;
                }

                let xkb_keycode = key + 8;
                let lang = state.mru.current();
                let (utf8, keysym) = match lang {
                    Language::Ru => (
                        state.ru_xkb.key_get_utf8(xkb::Keycode::new(xkb_keycode)),
                        state.ru_xkb.key_get_one_sym(xkb::Keycode::new(xkb_keycode)),
                    ),
                    Language::En | Language::Jp => (
                        state.en_xkb.key_get_utf8(xkb::Keycode::new(xkb_keycode)),
                        state.en_xkb.key_get_one_sym(xkb::Keycode::new(xkb_keycode)),
                    ),
                };

                // Typing a printable character fixes the active language as
                // the most recently used one. EN forwards printable keys too,
                // so this must not depend on the engine action. Password
                // fields must leave the MRU order untouched.
                if pressed && state.saved_lang_before_password.is_none() {
                    state.mru.note_key_press(&utf8);
                }

                let kd = if pressed {
                    xkb::KeyDirection::Down
                } else {
                    xkb::KeyDirection::Up
                };
                match lang {
                    Language::Ru => {
                        state.ru_xkb.update_key(xkb::Keycode::new(xkb_keycode), kd);
                    }
                    Language::En | Language::Jp => {
                        state.en_xkb.update_key(xkb::Keycode::new(xkb_keycode), kd);
                    }
                }

                let ev = reji_engines::KeyEvent {
                    pressed,
                    keycode: key,
                    keysym: keysym.into(),
                    utf8: utf8.clone(),
                    modifiers,
                };
                let action = state.engine.handle_key(ev);
                // EN forwards everything; RU commits printable characters;
                // JP drives composition in Mozc. Only IME-handled keys need a
                // daemon repeat, since the window never sees their vk press.
                let handled_for_repeat = matches!(
                    action,
                    reji_engines::EngineAction::Commit(_)
                        | reji_engines::EngineAction::SetPreedit { .. }
                        | reji_engines::EngineAction::CommitAndSetPreedit { .. }
                );
                let forwarded_to_vk = state.apply_action(action, time, key, st);

                if pressed
                    && handled_for_repeat
                    && !forwarded_to_vk
                    && state.repeat_rate > 0
                    && !state.is_modifier_key(key)
                {
                    state.repeat = Some(RepeatState {
                        keycode: key,
                        keysym: keysym.into(),
                        utf8,
                        modifiers,
                    });
                    let interval_ms = 1000u64 / state.repeat_rate as u64;
                    let _ = state.repeat_tx.send(RepeatMsg::Start {
                        delay: Duration::from_millis(state.repeat_delay as u64),
                        interval: Duration::from_millis(interval_ms),
                        generation: state.repeat_generation,
                    });
                }
                state.sync_jp_mode();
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

fn socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(base).join("reji.sock")
}

/// Parse the daemon-side `set <lang>` command without imposing extra args.
fn parse_set_command(cmd: &str) -> Option<Language> {
    Language::parse(cmd.strip_prefix("set ")?.trim())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let args: Vec<String> = std::env::args().collect();
    let sp = socket_path();

    if args.len() > 1 {
        match args[1].as_str() {
            "switch" | "status" => {
                let mut stream = UnixStream::connect(&sp)?;
                writeln!(stream, "{}", args[1])?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap_or(0);
                print!("{}", String::from_utf8_lossy(&buf[..n]));
                return Ok(());
            }
            "set" => {
                let Some(value) = args.get(2) else {
                    eprintln!("usage: reji set <en|ru|jp>");
                    return Ok(());
                };
                let Some(lang) = Language::parse(value) else {
                    eprintln!("invalid language: {value}");
                    return Ok(());
                };
                let mut stream = UnixStream::connect(&sp)?;
                writeln!(stream, "set {}", lang.as_str())?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).unwrap_or(0);
                print!("{}", String::from_utf8_lossy(&buf[..n]));
                return Ok(());
            }
            "watch" => {
                let mut stream = UnixStream::connect(&sp)?;
                stream.write_all(b"watch\n")?;
                let stdout = std::io::stdout();
                let mut out = stdout.lock();
                let mut buf = [0u8; 512];
                let mut pending = Vec::new();
                loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e.into()),
                    };
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(line) = take_line(&mut pending) {
                        if line.is_empty() {
                            continue;
                        }
                        writeln!(out, "{}", String::from_utf8_lossy(&line))?;
                        out.flush()?;
                    }
                }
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

    let (repeat_tx, repeat_channel) = channel::channel::<RepeatMsg>();
    let mut app = App::new(repeat_tx)?;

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
                            let _ = writeln!(stream, "{}", app.mru.current().label());
                        } else if let Some(lang) = parse_set_command(cmd) {
                            app.set_language(lang);
                            let _ = stream.write_all(b"ok\n");
                        } else if cmd.starts_with("set ") {
                            let _ = stream.write_all(b"invalid language\n");
                        } else if cmd == "watch" {
                            let lang = app.mru.current();
                            app.watchers.add(stream, lang, app.jp_mode);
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

    #[test]
    fn modifier_bits_are_decoded_from_the_grab_event() {
        let none = modifiers_from_bits(0);
        assert_eq!(none, Modifiers::default());
        assert!(!has_bypass_modifier(none));

        let shift = modifiers_from_bits(1);
        assert!(shift.shift);
        assert!(!has_bypass_modifier(shift), "Shift must not bypass RU text");

        let ctrl = modifiers_from_bits(4);
        assert!(ctrl.ctrl);
        assert!(has_bypass_modifier(ctrl));

        let alt = modifiers_from_bits(8);
        assert!(alt.alt);
        assert!(has_bypass_modifier(alt));

        let super_key = modifiers_from_bits(64);
        assert!(super_key.super_key);
        assert!(has_bypass_modifier(super_key));
    }

    #[test]
    fn combined_modifiers_bypass_even_without_shift() {
        // A hotkey may be pressed with several modifiers at once; none of
        // them may turn the key into committed text.
        for bits in [
            4,
            8,
            64,
            4 | 1,
            8 | 1,
            64 | 1,
            4 | 8 | 64,
            1 | 2 | 4 | 8 | 64,
        ] {
            let mods = modifiers_from_bits(bits);
            assert!(
                has_bypass_modifier(mods),
                "modifier bits {bits} must bypass the engine"
            );
        }
    }

    #[test]
    fn waybar_json_uses_waybar_custom_module_fields() {
        let mode = JpMode::default();
        assert_eq!(
            waybar_json(Language::En, mode),
            r#"{"text": "English", "alt": "en", "class": "en"}"#
        );
        assert_eq!(
            waybar_json(Language::Ru, mode),
            r#"{"text": "Русский", "alt": "ru", "class": "ru"}"#
        );
        assert_eq!(
            waybar_json(Language::Jp, mode),
            r#"{"text": "あ", "alt": "jp", "class": "jp", "tooltip": "Japanese (Hiragana)"}"#
        );
    }

    #[test]
    fn jp_submodes_change_the_waybar_indicator() {
        // Independent tester: check both the glyph and the tooltip for every
        // composition mode Mozc can report.
        for (mode, text, tooltip) in [
            (JpMode::Hiragana, "あ", "Japanese (Hiragana)"),
            (JpMode::FullKatakana, "ア", "Japanese (FullKatakana)"),
            (JpMode::HalfKatakana, "ｱ", "Japanese (HalfKatakana)"),
            (JpMode::Direct, "A", "Japanese (Direct)"),
            (JpMode::HalfAscii, "A", "Japanese (HalfAscii)"),
            (JpMode::FullAscii, "A", "Japanese (FullAscii)"),
        ] {
            let json = waybar_json(Language::Jp, mode);
            assert!(json.contains(&format!(r#""text": "{text}""#)), "{json}");
            assert!(
                json.contains(&format!(r#""tooltip": "{tooltip}""#)),
                "{json}"
            );
            assert!(json.contains(r#""class": "jp""#), "{json}");
        }
        // EN/RU must never leak a JP submode into their payload.
        assert!(!waybar_json(Language::Ru, JpMode::HalfKatakana).contains("tooltip"));
    }

    #[test]
    fn password_purposes_are_exactly_password_and_pin() {
        for value in [8, 9] {
            assert!(is_password_purpose(value), "purpose {value} is a password");
        }
        for value in [0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 12, 13, u32::MAX] {
            assert!(
                !is_password_purpose(value),
                "purpose {value} is not a password"
            );
        }
    }

    #[test]
    fn set_command_parser_accepts_only_supported_languages() {
        assert_eq!(parse_set_command("set en"), Some(Language::En));
        assert_eq!(parse_set_command("set RU"), Some(Language::Ru));
        assert_eq!(parse_set_command("set jp\n"), Some(Language::Jp));
        assert_eq!(parse_set_command("set de"), None);
        assert_eq!(parse_set_command("set"), None);
        assert_eq!(parse_set_command("switch"), None);
    }

    fn read_line(client: &mut UnixStream) -> String {
        let mut buf = [0u8; 256];
        let n = client.read(&mut buf).unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[test]
    fn watch_clients_get_initial_state_and_every_update() {
        let mut watchers = Watchers::new();
        let (daemon_a, mut client_a) = UnixStream::pair().unwrap();
        let (daemon_b, mut client_b) = UnixStream::pair().unwrap();
        watchers.add(daemon_a, Language::En, JpMode::default());
        watchers.add(daemon_b, Language::En, JpMode::default());

        let expected_en = format!("{}\n", waybar_json(Language::En, JpMode::default()));
        assert_eq!(read_line(&mut client_a), expected_en);
        assert_eq!(read_line(&mut client_b), expected_en);

        watchers.broadcast(Language::Ru, JpMode::default());
        let expected_ru = format!("{}\n", waybar_json(Language::Ru, JpMode::default()));
        assert_eq!(read_line(&mut client_a), expected_ru);
        assert_eq!(read_line(&mut client_b), expected_ru);
        assert_eq!(watchers.clients.len(), 2);
    }

    #[test]
    fn watch_clients_receive_jp_submode_changes() {
        let mut watchers = Watchers::new();
        let (daemon, mut client) = UnixStream::pair().unwrap();
        watchers.add(daemon, Language::Jp, JpMode::Hiragana);
        assert_eq!(
            read_line(&mut client),
            format!("{}\n", waybar_json(Language::Jp, JpMode::Hiragana))
        );

        watchers.broadcast(Language::Jp, JpMode::FullKatakana);
        assert_eq!(
            read_line(&mut client),
            format!("{}\n", waybar_json(Language::Jp, JpMode::FullKatakana))
        );
    }

    #[test]
    fn disconnected_watch_clients_are_removed_silently() {
        let mut watchers = Watchers::new();
        let (daemon_a, client_a) = UnixStream::pair().unwrap();
        let (daemon_b, mut client_b) = UnixStream::pair().unwrap();
        watchers.add(daemon_a, Language::Ru, JpMode::default());
        watchers.add(daemon_b, Language::Ru, JpMode::default());
        assert_eq!(
            read_line(&mut client_b),
            format!("{}\n", waybar_json(Language::Ru, JpMode::default()))
        );
        drop(client_a);

        watchers.broadcast(Language::Jp, JpMode::default());

        assert_eq!(watchers.clients.len(), 1);
        assert_eq!(
            read_line(&mut client_b),
            format!("{}\n", waybar_json(Language::Jp, JpMode::default()))
        );
    }

    #[test]
    fn watch_line_decoding_keeps_split_utf8_sequences() {
        let full = format!("{}\n", waybar_json(Language::Jp, JpMode::Hiragana));
        // Split inside a multi-byte character: a partial line must not be
        // emitted or decoded until the rest arrives.
        let split = full.find('あ').unwrap() + 1;
        let mut pending = full.as_bytes()[..split].to_vec();
        assert_eq!(take_line(&mut pending), None);

        pending.extend_from_slice(&full.as_bytes()[split..]);
        assert_eq!(
            take_line(&mut pending),
            Some(waybar_json(Language::Jp, JpMode::Hiragana).into_bytes())
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn caps_lock_bit_does_not_bypass() {
        // Locked modifiers are reported in mods_locked and merged into the
        // same bitmask; Caps alone must still allow RU text input.
        let mods = modifiers_from_bits(2);
        assert!(!has_bypass_modifier(mods));
        assert!(!mods.shift && !mods.ctrl && !mods.alt && !mods.super_key);
    }

    fn test_app() -> App {
        let (tx, _rx) = channel::channel::<RepeatMsg>();
        App::new(tx).expect("xkb states must compile in tests")
    }

    #[test]
    fn set_language_promotes_the_choice_and_resets_the_series() {
        let mut app = test_app();
        app.set_language(Language::Ru);
        assert_eq!(app.mru.current(), Language::Ru);
        assert_eq!(app.mru.order(), &[Language::Ru, Language::En, Language::Jp]);
        assert_eq!(app.mru.cycle_pos(), 0);
        assert_eq!(app.mru.last_switch_at(), None);
        assert_eq!(app.watchers.clients.len(), 0);
    }

    #[test]
    fn password_field_forces_en_without_reordering_mru() {
        let mut app = test_app();
        app.set_language(Language::Ru);
        let before = app.mru.order().to_vec();

        app.enter_password_field();
        assert_eq!(app.saved_lang_before_password, Some(Language::Ru));
        assert_eq!(app.mru.current(), Language::En);
        assert_eq!(app.mru.order(), before, "MRU order must be preserved");

        // Repeated ContentType events for the same field keep the saved language.
        app.enter_password_field();
        assert_eq!(app.saved_lang_before_password, Some(Language::Ru));
        assert_eq!(app.mru.current(), Language::En);

        // `switch` must not break the forced-EN state while typing a password.
        app.switch_language();
        assert_eq!(app.mru.current(), Language::En);
        assert_eq!(app.mru.order(), before);

        app.leave_password_field();
        assert_eq!(app.saved_lang_before_password, None);
        assert_eq!(app.mru.current(), Language::Ru);
        assert_eq!(app.mru.order(), before);
    }

    #[test]
    fn explicit_set_overrides_a_password_override() {
        let mut app = test_app();
        app.enter_password_field();
        assert_eq!(app.mru.current(), Language::En);

        app.set_language(Language::Ru);
        assert_eq!(app.saved_lang_before_password, None);
        assert_eq!(app.mru.current(), Language::Ru);
        assert_eq!(app.mru.order(), &[Language::Ru, Language::En, Language::Jp]);

        // Leaving a field that no longer exists must not undo the choice.
        app.leave_password_field();
        assert_eq!(app.mru.current(), Language::Ru);
    }

    #[test]
    fn deactivate_restores_the_language_saved_before_a_password() {
        let mut app = test_app();
        app.set_language(Language::Ru);
        app.enter_password_field();
        app.leave_password_field();
        assert_eq!(app.mru.current(), Language::Ru);
    }

    #[test]
    fn set_language_swaps_the_actual_engine() {
        // Regression: Waybar state and the active engine must move together.
        let mut app = test_app();
        let en_press = reji_engines::KeyEvent {
            pressed: true,
            keycode: 30,
            keysym: 0x61,
            utf8: "a".into(),
            modifiers: Modifiers::default(),
        };
        assert_eq!(
            app.engine.handle_key(en_press),
            reji_engines::EngineAction::PassThrough
        );

        app.set_language(Language::Ru);
        let ru_press = reji_engines::KeyEvent {
            pressed: true,
            keycode: 30,
            keysym: 0,
            utf8: "ф".into(),
            modifiers: Modifiers::default(),
        };
        assert_eq!(
            app.engine.handle_key(ru_press),
            reji_engines::EngineAction::Commit("ф".into())
        );
    }

    #[test]
    fn switch_language_swaps_the_actual_engine() {
        let mut app = test_app();
        app.switch_language(); // EN -> RU (first series)
        assert_eq!(app.mru.current(), Language::Ru);

        let ru_press = reji_engines::KeyEvent {
            pressed: true,
            keycode: 30,
            keysym: 0,
            utf8: "й".into(),
            modifiers: Modifiers::default(),
        };
        assert_eq!(
            app.engine.handle_key(ru_press),
            reji_engines::EngineAction::Commit("й".into())
        );
    }
}
