use anyhow::Result;
use std::os::fd::AsFd;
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

struct App {
    seat: Option<WlSeat>,
    input_method_manager: Option<ZwpInputMethodManagerV2>,
    input_method: Option<ZwpInputMethodV2>,
    keyboard_grab: Option<ZwpInputMethodKeyboardGrabV2>,
    vk_manager: Option<ZwpVirtualKeyboardManagerV1>,
    vk: Option<ZwpVirtualKeyboardV1>,
    serial: u32,
    running: bool,
}

impl App {
    fn new() -> Self {
        Self {
            seat: None,
            input_method_manager: None,
            input_method: None,
            keyboard_grab: None,
            vk_manager: None,
            vk: None,
            serial: 0,
            running: true,
        }
    }
}

// WlRegistry dispatch (registry_queue_init requires this; actual handling is done by RegistryState)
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
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_v2::Event;
        match event {
            Event::Activate => {
                info!("input method activate");
                // grab keyboard
                if state.keyboard_grab.is_none() {
                    match proxy.grab_keyboard(qh, ()) {
                        grab => {
                            state.keyboard_grab = Some(grab);
                        }
                    }
                }
                // create virtual keyboard if needed
                if state.vk.is_none() {
                    if let (Some(mgr), Some(seat)) = (&state.vk_manager, &state.seat) {
                        match mgr.create_virtual_keyboard(seat, qh, ()) {
                            vk => state.vk = Some(vk),
                        }
                    }
                }
            }
            Event::Deactivate => {
                info!("input method deactivate");
                // release grab
                if let Some(grab) = state.keyboard_grab.take() {
                    grab.release();
                }
            }
            Event::Done => {
                // increment serial
                state.serial = state.serial.wrapping_add(1);
                // commit with current serial? only when needed; keep latest
                debug!("done serial={}", state.serial);
            }
            Event::SurroundingText { .. } => {}
            Event::TextChangeCause { .. } => {}
            Event::ContentType { .. } => {}
            Event::Unavailable => {
                warn!("input method unavailable");
                state.running = false;
            }
            _ => {}
        }
        let _ = (conn,);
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
                debug!("grab key key={} state={} time={}", key, st, time);
                if let Some(vk) = &state.vk {
                    vk.key(time, key, st);
                }
            }
            GrabEvent::Modifiers {
                serial: _,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => {
                if let Some(vk) = &state.vk {
                    vk.modifiers(mods_depressed, mods_latched, mods_locked, group);
                }
            }
            GrabEvent::RepeatInfo { rate, delay } => {
                // virtual keyboard has no repeat_info request; ignore
                let _ = (rate, delay);
            }
            _ => {}
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let conn =
        Connection::connect_to_env().map_err(|e| anyhow::anyhow!("connect to wayland: {e}"))?;
    let (globals, mut event_queue) =
        registry_queue_init(&conn).map_err(|e| anyhow::anyhow!("registry: {e}"))?;
    let qh = event_queue.handle();

    let mut app = App::new();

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

    info!("reji daemon started");

    while app.running {
        if let Err(e) = event_queue.blocking_dispatch(&mut app) {
            warn!("dispatch error: {:#}", e);
            break;
        }
    }

    Ok(())
}
