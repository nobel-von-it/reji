# reji

Minimalist Wayland IME for **Niri** (Smithay) in Rust. Languages: **EN, RU, JP**.

| Language | Behavior |
|----------|----------|
| EN | Every key → `zwp_virtual_keyboard_v1` (pass-through) |
| RU | Printable chars committed directly; everything else forwarded |
| JP | `mozc_server` over UNIX socket with preedit + candidates |

## Features

- Wayland `input-method-unstable-v2` + `zwp_virtual-keyboard-v1`
- Switch cycle: `EN → RU → JP → EN` (via UNIX socket, no global hotkeys)
- `reji switch` / `reji status` / `reji set <en\|ru\|jp>` / `reji watch`
- Password/PIN fields auto-forced to EN (`content_purpose` 8/9)
- Waybar-ready JSON output
- Key repeat for IME-handled keys (RU commits, JP preedit/commit)
- No X11, D-Bus, IBus, Fcitx, or `v1` protocol

## Install

**Arch (PKGBUILD):**
```bash
cd packaging && makepkg -si
```

**From source:**
```bash
cargo build --release
# binary: target/release/reji
```

Installs `/usr/bin/reji`, systemd user unit, `.desktop` launcher, and `assets/icon.png` to `/usr/share/icons/hicolor/256x256/apps/reji.png`.

## Usage

Start daemon: `reji` (binds `$XDG_RUNTIME_DIR/reji.sock`)

Then:
- `reji switch` — next language
- `reji status` — current language (`EN`/`RU`/`JP`)
- `reji set ru` — explicit language
- `reji watch` — line-delimited JSON for Waybar

**Waybar example:**
```json
{"custom/reji": {"exec": "reji watch", "on-click": "reji switch", "return-type": "json"}}
```

## Architecture

3 crates: `frontend` (Wayland event loop + UNIX socket IPC), `engines` (pure Rust logic, no Wayland), `ui` (popup rendering, unused in current sprint).

JP engine connects lazily to `mozc_server` (`~/.config/mozc/.session.ipc`, fallback `~/.mozc/.session.ipc`, starts `/usr/lib/mozc/mozc_server` if needed).

## Constraints

No `.unwrap()`/`.expect()` in the Wayland loop. All `engines` logic unit-tested without Wayland. Protocol changes checked against `input-method-unstable-v2` / `virtual-keyboard-unstable-v1`.

MIT License.
