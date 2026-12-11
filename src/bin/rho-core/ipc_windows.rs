//! Local named-pipe transport for the host and its clients, standing in for
//! the Unix-domain socket. One pipe instance per connection; the exchange is
//! the same line protocol. Only processes of the host's user may connect: the
//! host compares the client's process token user with its own.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use rho_core::os;

/// The pipe's name inside the host's state directory.
pub const SOCKET_NAME: &str = "host.sock";

/// The named pipe the host serves for a state dir. The full state dir path
/// is hashed into the pipe name so two projects on one machine never collide
/// (temp dirs share their leaf name); the state-dir lock still guarantees one
/// host per state dir.
pub fn pipe_name(state_dir: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    state_dir.hash(&mut hasher);
    let hash = hasher.finish();
    PathBuf::from(format!(r"\\.\pipe\rho-core.{hash:016x}.{SOCKET_NAME}"))
}

/// A blocking duplex stream over one named-pipe instance.
pub struct IpcStream {
    handle: OwnedHandle,
    /// Timeout for the next write, mirroring Unix write timeouts.
    write_timeout: Option<Duration>,
}

const CONNECT_WAIT: Duration = Duration::from_secs(2);

impl IpcStream {
    /// Connects to the host's pipe, waiting up to `CONNECT_WAIT` when busy.
    pub fn connect(path: &Path) -> io::Result<Self> {
        let wide = os::to_wide(&path.as_os_str().to_string_lossy());
        let deadline = Instant::now() + CONNECT_WAIT;
        loop {
            // SAFETY: a NUL-terminated wide path.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    0xC0000000u32, // GENERIC_READ | GENERIC_WRITE
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
                // SAFETY: taking ownership of the handle CreateFileW returned.
                return Ok(Self {
                    handle: unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) },
                    write_timeout: None,
                });
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    let wait_ms = remaining.as_millis().min(250).max(1) as u32;
                    // SAFETY: a NUL-terminated wide pipe name.
                    let _ = unsafe { WaitNamedPipeW(wide.as_ptr(), wait_ms) };
                    continue;
                }
            }
            return Err(error);
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        // Reads are synchronous; the timeout is enforced by the caller's
        // deadline on the greeting/reply waits, not by the pipe.
        let _ = timeout;
        Ok(())
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.write_timeout = timeout;
        Ok(())
    }

    /// The user-sid equality check against this host's own token.
    pub fn peer_is_own_user(&self) -> Result<(), String> {
        let own = os::current_process_user_sid()
            .map_err(|e| format!("this process's user is unavailable: {e}"))?;
        let pid = pipe_client_pid(self.handle.as_raw_handle() as HANDLE)
            .map_err(|e| format!("peer process is unavailable: {e}"))?;
        let peer =
            os::process_user_sid(pid).map_err(|e| format!("peer user is unavailable: {e}"))?;
        if own == peer {
            Ok(())
        } else {
            Err(format!(
                "peer user is not this host's user (peer sid {:?}, own sid {:?})",
                hex_short(&peer),
                hex_short(&own)
            ))
        }
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the handle is live for as long as this stream is.
        unsafe { os::read_pipe(self.handle.as_raw_handle() as HANDLE, buf) }
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the handle is live for as long as this stream is.
        unsafe { os::write_pipe(self.handle.as_raw_handle() as HANDLE, buf)? }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for &IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the handle is live for as long as this stream is.
        unsafe { os::read_pipe(self.handle.as_raw_handle() as HANDLE, buf) }
    }
}

impl Write for &IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the handle is live for as long as this stream is.
        unsafe { os::write_pipe(self.handle.as_raw_handle() as HANDLE, buf)? }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A listening named pipe. `bind` opens the first pipe instance before the
/// host prints its ready line, and `accept` always creates the replacement
/// server instance before closing a timed-out handle or handing off a
/// connected stream so the pipe never drops to zero listening instances.
pub struct IpcListener {
    path: PathBuf,
    next: Option<OwnedHandle>,
}

fn create_instance(path: &Path, first: bool) -> io::Result<OwnedHandle> {
    let wide = os::to_wide(&path.as_os_str().to_string_lossy());
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: a NUL-terminated wide name and valid mode constants.
    let handle = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            64 << 10,
            64 << 10,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        let error = io::Error::last_os_error();
        if first && error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "a pipe server with this name already exists",
            ));
        }
        return Err(error);
    }
    // SAFETY: taking ownership of the handle CreateNamedPipeW returned.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
}

impl IpcListener {
    /// Creates the first server pipe instance so clients arriving immediately
    /// after the host's `ready` line find an open pipe in the kernel.
    pub fn bind(path: &Path) -> io::Result<Self> {
        // Named pipes need no filesystem cleanup; `FILE_FLAG_FIRST_PIPE_INSTANCE`
        // refuses a duplicate server if another host holds this pipe name.
        let first = create_instance(path, true)?;
        Ok(Self {
            path: path.to_path_buf(),
            next: Some(first),
        })
    }

    /// Accepts one client, waiting up to `timeout` for the connection.
    /// Returns `Ok(None)` on timeout while keeping a live server instance open.
    pub fn accept(&mut self, timeout: Duration) -> io::Result<Option<IpcStream>> {
        let current = match self.next.take() {
            Some(handle) => handle,
            None => match create_instance(&self.path, false) {
                Ok(handle) => handle,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => return Ok(None),
                Err(e) => return Err(e),
            },
        };
        let raw = current.as_raw_handle() as HANDLE;
        // SAFETY: default security attributes and unnamed manual-reset event.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event == INVALID_HANDLE_VALUE || event.is_null() {
            let error = io::Error::last_os_error();
            self.next = Some(current);
            return Err(error);
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..OVERLAPPED::default()
        };
        // SAFETY: `raw` is live and `overlapped` stays on the stack until completion or cancellation.
        let started = unsafe { ConnectNamedPipe(raw, &mut overlapped) };
        let mut pending_io = false;
        let mut connected = if started != 0 {
            true
        } else {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == ERROR_PIPE_CONNECTED as i32 => {
                    // Client connected between CreateNamedPipeW and ConnectNamedPipe.
                    true
                }
                Some(code) if code == ERROR_IO_PENDING as i32 => {
                    pending_io = true;
                    let wait_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
                    // SAFETY: a valid event handle.
                    unsafe { WaitForSingleObject(event, wait_ms) == WAIT_OBJECT_0 }
                }
                _ => {
                    self.next = create_instance(&self.path, false).ok();
                    // SAFETY: the event handle returned by CreateEventW above.
                    unsafe { CloseHandle(event) };
                    return Err(error);
                }
            }
        };
        if pending_io && !connected {
            let replacement = create_instance(&self.path, false).ok();
            // SAFETY: cancel the pending overlapped ConnectNamedPipe and wait for IRP completion
            // before `overlapped` leaves the stack or `current` closes.
            unsafe { CancelIo(raw) };
            let mut transferred = 0u32;
            if unsafe { GetOverlappedResult(raw, &overlapped, &mut transferred, 1) } != 0 {
                connected = true;
                self.next = replacement;
            } else {
                // SAFETY: the event handle returned by CreateEventW above.
                unsafe { CloseHandle(event) };
                drop(current);
                self.next = replacement;
                return Ok(None);
            }
        } else if connected {
            self.next = create_instance(&self.path, false).ok();
        }
        // SAFETY: the event handle returned by CreateEventW above.
        unsafe { CloseHandle(event) };
        if !connected {
            return Ok(None);
        }
        Ok(Some(IpcStream {
            handle: current,
            write_timeout: None,
        }))
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        // Pipe instances close with their handles; the name disappears when
        // the last server instance closes. Nothing to unlink.
    }
}

fn pipe_client_pid(handle: HANDLE) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: a valid pipe server handle and out-pointer.
    if unsafe { GetNamedPipeClientProcessId(handle, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

fn hex_short(bytes: &[u8]) -> String {
    bytes
        .iter()
        .rev()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}
