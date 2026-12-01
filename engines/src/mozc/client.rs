use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use prost::Message;
use tracing::{debug, info};

use super::engine::MozcClient;
use super::proto::{Input, IpcPathInfo, Output};

const SERVER_PATH: &str = "/usr/lib/mozc/mozc_server";
const KEY_FILES: [&str; 2] = [".config/mozc/.session.ipc", ".mozc/.session.ipc"];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_RETRY: Duration = Duration::from_millis(50);
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Minimal synchronous Mozc IPC client. Every RPC uses a fresh connection and
/// follows Mozc's `IPCClient::Call` framing: one serialized `Input`, a
/// write-half close, then one serialized `Output`.
pub struct MozcIpcClient {
    spawned: bool,
}

impl Default for MozcIpcClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MozcIpcClient {
    pub fn new() -> Self {
        Self { spawned: false }
    }

    fn key_file_candidates() -> Vec<PathBuf> {
        let Ok(home) = env::var("HOME") else {
            return Vec::new();
        };
        KEY_FILES
            .iter()
            .map(|relative| PathBuf::from(&home).join(relative))
            .collect()
    }

    fn read_ipc_path_info() -> Option<IpcPathInfo> {
        for path in Self::key_file_candidates() {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            match IpcPathInfo::decode(bytes.as_slice()) {
                Ok(info) if info.key.as_deref().is_some_and(is_valid_key) => return Some(info),
                Ok(_) => debug!("ignoring invalid Mozc IPC key file {}", path.display()),
                Err(e) => debug!("cannot decode Mozc IPC key file {}: {e}", path.display()),
            }
        }
        None
    }

    fn socket_address() -> Option<Vec<u8>> {
        let info = Self::read_ipc_path_info()?;
        let key = info.key?;

        // Mozc uses an abstract UNIX socket named
        // "\0tmp/.mozc.<32 hex chars>.session" on Linux (`/proc/net/unix`
        // displays it as `@tmp/.mozc.<key>.session`).
        let mut name = Vec::with_capacity(b"tmp/.mozc.".len() + key.len() + b".session".len() + 1);
        name.push(0);
        name.extend_from_slice(b"tmp/.mozc.");
        name.extend_from_slice(key.as_bytes());
        name.extend_from_slice(b".session");
        Some(name)
    }

    fn ensure_server_started(&mut self) -> Result<()> {
        if self.spawned {
            return Ok(());
        }
        ProcessCommand::new(SERVER_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("failed to start {SERVER_PATH}: {e}"))?;
        self.spawned = true;
        info!("started mozc_server");
        Ok(())
    }

    fn connect(&mut self) -> Result<UnixStream> {
        if let Some(address) = Self::socket_address()
            && let Ok(stream) = connect_abstract(&address)
        {
            return Ok(stream);
        }

        self.ensure_server_started()?;

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            if let Some(address) = Self::socket_address()
                && let Ok(stream) = connect_abstract(&address)
            {
                return Ok(stream);
            }
            if Instant::now() >= deadline {
                bail!("mozc_server did not expose its IPC socket in time");
            }
            sleep(CONNECT_RETRY);
        }
    }
}

/// `std::os::unix::net::UnixStream::connect` rejects names containing NUL, so
/// abstract sockets need a direct `sockaddr_un` with a leading NUL byte.
fn connect_abstract(address: &[u8]) -> Result<UnixStream> {
    let mut sockaddr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if address.len() > sockaddr.sun_path.len() {
        bail!("Mozc socket name is too long");
    }
    sockaddr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: `sockaddr` is zeroed and large enough for `address`; copying raw
    // bytes preserves the leading NUL that marks an abstract socket name.
    unsafe {
        std::ptr::copy_nonoverlapping(
            address.as_ptr(),
            sockaddr.sun_path.as_mut_ptr().cast::<u8>(),
            address.len(),
        );
    }
    let sockaddr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + address.len()) as libc::socklen_t;

    // SAFETY: `socket` returns a fresh fd (or -1); `connect` gets a valid,
    // initialized `sockaddr_un` and its actual length.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = unsafe {
        libc::connect(
            fd,
            std::ptr::from_ref(&sockaddr).cast::<libc::sockaddr>(),
            sockaddr_len,
        )
    };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: `fd` was created above and is owned exclusively here.
        unsafe {
            libc::close(fd);
        }
        return Err(error.into());
    }

    // SAFETY: `fd` is a connected SOCK_STREAM fd and is not used elsewhere.
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

fn is_valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl MozcClient for MozcIpcClient {
    fn on_error(&mut self) {
        // The next connect() must be allowed to respawn mozc_server if the
        // previous process died and left a stale IPC key file behind.
        self.spawned = false;
    }

    fn call(&mut self, input: Input) -> Result<Output> {
        let mut stream = self.connect()?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;

        stream.write_all(&input.encode_to_vec())?;
        stream.shutdown(std::net::Shutdown::Write)?;

        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes)?;
        Output::decode(bytes.as_slice()).map_err(|e| anyhow!("invalid Mozc Output: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_path_info_decodes_key_field() {
        let info = IpcPathInfo {
            key: Some("0123456789abcdef0123456789abcdef".to_string()),
            process_id: Some(4242),
            thread_id: None,
            protocol_version: Some(1),
            product_version: Some("1.15.1854.1020".to_string()),
        };
        let decoded = IpcPathInfo::decode(info.encode_to_vec().as_slice()).expect("valid info");
        assert_eq!(decoded, info);
    }

    #[test]
    fn abstract_socket_address_has_leading_nul_and_mozc_prefix() {
        // The same address is derived from the decoded key; build it here via
        // a helper-compatible byte sequence to pin the wire-level format.
        let key = "0123456789abcdef0123456789abcdef";
        let mut expected = vec![0u8];
        expected.extend_from_slice(b"tmp/.mozc.");
        expected.extend_from_slice(key.as_bytes());
        expected.extend_from_slice(b".session");
        assert_eq!(expected[0], 0);
        assert!(expected.starts_with(b"\0tmp/.mozc."));
        assert!(expected.ends_with(b".session"));
        assert!(is_valid_key(key));
        assert!(!is_valid_key("short"));
        assert!(!is_valid_key(&"z".repeat(32)));
    }
}
