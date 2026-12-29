//! Local Unix-domain socket transport for the host and its clients. One
//! connection per accepted socket; the exchange is the same line protocol.
//! Only processes of the host's user may connect, checked through peer creds.
//!
//! When `<state_dir>/host.sock` fits within POSIX `sockaddr_un.sun_path`
//! (103 bytes on macOS/BSD, 107 bytes on Linux), the host binds it directly.
//! When the canonical state directory is deeper, the host binds a short
//! deterministic socket inside a user-private (`0700`) runtime directory and
//! records endpoint metadata inside `state_dir` under the storage lock.

use std::ffi::{CString, OsStr};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The socket's name inside the host's state directory.
pub const SOCKET_NAME: &str = "host.sock";

/// Endpoint metadata written atomically inside `state_dir` while a host runs.
pub const ENDPOINT_METADATA_NAME: &str = "host.endpoint.json";

/// Upper bound on reading `host.endpoint.json`.
const MAX_ENDPOINT_METADATA_BYTES: u64 = 8 << 10;

/// Sample relocated filename (`h-<32hex>.sock`, 39 bytes) used for length checks.
const SAMPLE_SHORT_SOCKET_NAME: &str = "h-0123456789abcdef0123456789abcdef.sock";

/// Endpoint record persisted inside `state_dir` so clients and supervisors can
/// transparently discover the bound socket path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointMetadata {
    pub socket_path: PathBuf,
    pub state_dir: PathBuf,
    pub pid: u32,
}

/// Maximum usable byte length for a Unix domain socket path on this platform
/// (`sizeof(sockaddr_un.sun_path) - 1`, leaving room for the trailing NUL).
pub fn max_socket_path_bytes() -> usize {
    // SAFETY: zeroed sockaddr_un is only inspected for its sun_path array length.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len().saturating_sub(1)
}

/// The direct socket path inside a state directory (`<state_dir>/host.sock`).
pub fn pipe_name(state_dir: &Path) -> PathBuf {
    state_dir.join(SOCKET_NAME)
}

fn current_euid() -> libc::uid_t {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

/// Deterministic 32-hex-char (128-bit) SHA-256 digest of a canonical state dir.
pub fn state_dir_hash(canonical_state_dir: &Path) -> String {
    let digest = Sha256::digest(canonical_state_dir.as_os_str().as_bytes());
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Deterministic filename for a relocated host socket: `h-<32hex>.sock`.
pub fn short_socket_filename(canonical_state_dir: &Path) -> String {
    format!("h-{}.sock", state_dir_hash(canonical_state_dir))
}

fn fits_socket_limit(path: &Path) -> bool {
    path.as_os_str().as_bytes().len() <= max_socket_path_bytes()
}

/// Verifies `dir` is an existing real directory (not a symlink) owned by `euid`
/// and private (`0700`). When `fix_mode` is true and ownership/type already
/// match, tightens permissions via `fchmod` on the opened descriptor.
fn verify_private_dir(dir: &Path, euid: libc::uid_t, fix_mode: bool) -> io::Result<()> {
    let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("runtime socket directory `{}` contains NUL", dir.display()),
        )
    })?;
    // SAFETY: valid NUL-terminated path and POSIX open flags. `O_NOFOLLOW`
    // refuses a symlink at the final path component while still traversing `/tmp`.
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: zeroed stat is a valid out-parameter for fstat.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "runtime socket directory `{}` is not a directory",
                dir.display()
            ),
        ));
    }
    if stat.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "runtime socket directory `{}` is owned by uid {}, not {}",
                dir.display(),
                stat.st_uid,
                euid
            ),
        ));
    }
    let mode = stat.st_mode & 0o777;
    if (mode & 0o077) != 0 || (mode & 0o700) != 0o700 {
        if fix_mode {
            // SAFETY: `fd` is an owned directory descriptor verified to belong to `euid`.
            if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "runtime socket directory `{}` has unsafe mode {:04o}; expected 0700",
                    dir.display(),
                    mode
                ),
            ));
        }
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path, euid: libc::uid_t) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    verify_private_dir(dir, euid, true)
}

fn xdg_runtime_candidate(euid: libc::uid_t) -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR")?;
    if xdg.is_empty() {
        return None;
    }
    let base = PathBuf::from(xdg);
    if !base.is_absolute() {
        return None;
    }
    if verify_private_dir(&base, euid, false).is_err() {
        return None;
    }
    let dir = base.join("rho-core");
    if !fits_socket_limit(&dir.join(SAMPLE_SHORT_SOCKET_NAME)) {
        return None;
    }
    Some(dir)
}

fn tmp_runtime_candidate(euid: libc::uid_t) -> PathBuf {
    PathBuf::from(format!("/tmp/rho-u{euid}"))
}

/// Lists existing, already-verified trusted short runtime directories without
/// creating or modifying anything on disk (safe for read-only client probes).
fn existing_trusted_runtime_dirs(euid: libc::uid_t) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |candidate: PathBuf| {
        if fits_socket_limit(&candidate.join(SAMPLE_SHORT_SOCKET_NAME))
            && verify_private_dir(&candidate, euid, false).is_ok()
            && !dirs.contains(&candidate)
        {
            dirs.push(candidate);
        }
    };
    if let Some(xdg) = xdg_runtime_candidate(euid) {
        push(xdg);
    }
    let systemd_base = PathBuf::from(format!("/run/user/{euid}"));
    if verify_private_dir(&systemd_base, euid, false).is_ok() {
        push(systemd_base.join("rho-core"));
    }
    push(tmp_runtime_candidate(euid));
    dirs
}

/// Ensures a short user-private (`0700`) runtime directory exists for relocated
/// host sockets. Prefers a short private `XDG_RUNTIME_DIR/rho-core`, otherwise
/// creates and verifies `/tmp/rho-u<euid>`.
fn ensure_short_runtime_dir(euid: libc::uid_t) -> io::Result<PathBuf> {
    if let Some(xdg) = xdg_runtime_candidate(euid)
        && ensure_private_dir(&xdg, euid).is_ok()
    {
        return Ok(xdg);
    }
    let dir = tmp_runtime_candidate(euid);
    if !fits_socket_limit(&dir.join(SAMPLE_SHORT_SOCKET_NAME)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "short runtime socket directory `{}` exceeds {} bytes",
                dir.display(),
                max_socket_path_bytes()
            ),
        ));
    }
    ensure_private_dir(&dir, euid)?;
    Ok(dir)
}

/// Resolves the socket path a host should bind for `canonical_state_dir`.
/// Short paths keep `<state_dir>/host.sock` directly for backwards compatibility;
/// deeper paths relocate to a `0700` user-private short runtime socket.
pub fn resolve_bind_socket(canonical_state_dir: &Path) -> io::Result<PathBuf> {
    let direct = pipe_name(canonical_state_dir);
    if fits_socket_limit(&direct) {
        return Ok(direct);
    }
    let runtime_dir = ensure_short_runtime_dir(current_euid())?;
    let relocated = runtime_dir.join(short_socket_filename(canonical_state_dir));
    if !fits_socket_limit(&relocated) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "relocated socket path `{}` exceeds {} bytes",
                relocated.display(),
                max_socket_path_bytes()
            ),
        ));
    }
    Ok(relocated)
}

/// Atomically writes `host.endpoint.json` inside `state_dir` with mode `0600`
/// and returns its `(dev, ino)` identity so shutdown removes only its own file.
pub fn write_endpoint_metadata(
    canonical_state_dir: &Path,
    socket_path: &Path,
    pid: u32,
) -> io::Result<(u64, u64)> {
    let metadata = EndpointMetadata {
        socket_path: socket_path.to_path_buf(),
        state_dir: canonical_state_dir.to_path_buf(),
        pid,
    };
    let mut bytes = serde_json::to_vec(&metadata).map_err(io::Error::other)?;
    bytes.push(b'\n');

    let target = canonical_state_dir.join(ENDPOINT_METADATA_NAME);
    let tmp = canonical_state_dir.join(format!(".{ENDPOINT_METADATA_NAME}.{pid}.tmp"));
    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    socket_identity(&target)
}

/// Removes `host.endpoint.json` at shutdown unless another file replaced it.
pub fn remove_endpoint_metadata(canonical_state_dir: &Path, bound: (u64, u64)) {
    let target = canonical_state_dir.join(ENDPOINT_METADATA_NAME);
    remove_socket_file(&target, bound);
}

fn read_validated_endpoint_socket(
    canonical_state_dir: &Path,
    euid: libc::uid_t,
) -> Option<PathBuf> {
    let path = canonical_state_dir.join(ENDPOINT_METADATA_NAME);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .ok()?
        .take(MAX_ENDPOINT_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ENDPOINT_METADATA_BYTES {
        return None;
    }
    let endpoint: EndpointMetadata = serde_json::from_slice(&bytes).ok()?;
    if endpoint.state_dir != canonical_state_dir {
        return None;
    }
    if !endpoint.socket_path.is_absolute() || !fits_socket_limit(&endpoint.socket_path) {
        return None;
    }
    let direct = pipe_name(canonical_state_dir);
    if endpoint.socket_path == direct {
        return Some(endpoint.socket_path);
    }
    let expected_name = short_socket_filename(canonical_state_dir);
    if endpoint.socket_path.file_name() != Some(OsStr::new(&expected_name)) {
        return None;
    }
    let parent = endpoint.socket_path.parent()?;
    if verify_private_dir(parent, euid, false).is_err() {
        return None;
    }
    let parent_canon = fs::canonicalize(parent).ok()?;
    let trusted = existing_trusted_runtime_dirs(euid)
        .into_iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .any(|dir| dir == parent_canon);
    if !trusted {
        return None;
    }
    Some(endpoint.socket_path)
}

/// Resolves candidate Unix socket paths for a given `state_dir` without creating
/// any directories or modifying state.
pub fn resolve_state_dir_candidates(state_dir: &Path) -> Vec<PathBuf> {
    let Ok(canonical) = fs::canonicalize(state_dir) else {
        return Vec::new();
    };
    let euid = current_euid();
    let direct = pipe_name(&canonical);
    let mut candidates = Vec::new();
    let mut push = |path: PathBuf| {
        if fits_socket_limit(&path) && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if fits_socket_limit(&direct) {
        push(direct.clone());
    }
    if let Some(recorded) = read_validated_endpoint_socket(&canonical, euid) {
        push(recorded);
    }
    if !fits_socket_limit(&direct) {
        let filename = short_socket_filename(&canonical);
        for dir in existing_trusted_runtime_dirs(euid) {
            push(dir.join(&filename));
        }
    }
    candidates
}

/// Resolves candidate Unix socket paths from a client `--socket PATH` argument.
/// If `PATH` names `<state_dir>/host.sock`, transparently resolves relocated
/// sockets via endpoint metadata and deterministic short-path fallback.
pub fn resolve_socket_candidates(socket_arg: &Path) -> Vec<PathBuf> {
    if socket_arg.file_name() == Some(OsStr::new(SOCKET_NAME)) {
        let parent = match socket_arg.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let mut candidates = resolve_state_dir_candidates(parent);
        if candidates.is_empty() && fits_socket_limit(socket_arg) {
            candidates.push(socket_arg.to_path_buf());
        }
        return candidates;
    }
    if fits_socket_limit(socket_arg) {
        vec![socket_arg.to_path_buf()]
    } else {
        Vec::new()
    }
}

/// A blocking duplex stream over one accepted socket.
pub struct IpcStream {
    stream: UnixStream,
}

impl IpcStream {
    /// Connects to the host's socket.
    pub fn connect(path: &Path) -> io::Result<Self> {
        Ok(Self {
            stream: UnixStream::connect(path)?,
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// Peer credential check: only the host's own user may connect.
    pub fn peer_is_own_user(&self) -> Result<(), String> {
        let own = current_euid();
        match peer_uid(&self.stream) {
            Ok(uid) if uid == own => Ok(()),
            Ok(uid) => Err(format!("peer uid {uid} is not the host's uid {own}")),
            Err(error) => Err(format!("peer uid is unavailable: {error}")),
        }
    }
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: a connected socket descriptor and two valid out-pointers.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    // SAFETY: zeroed ucred is a valid out-parameter of the size passed.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a connected socket descriptor and a correctly sized buffer.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn peer_uid(_stream: &UnixStream) -> io::Result<libc::uid_t> {
    Err(io::Error::other(
        "peer credentials are not implemented here",
    ))
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Read for &IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.stream).read(buf)
    }
}

impl Write for &IpcStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&self.stream).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&self.stream).flush()
    }
}

/// A listening Unix socket.
pub struct IpcListener {
    listener: UnixListener,
}

impl IpcListener {
    /// Replaces only a socket left by an earlier host of this state dir.
    pub fn bind(path: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "`{}` exists and is not a socket; not replacing it",
                    path.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(Self { listener })
    }

    /// Accepts one client within `timeout`; `Ok(None)` when the deadline passed.
    pub fn accept(&mut self, timeout: Duration) -> io::Result<Option<IpcStream>> {
        self.listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    self.listener.set_nonblocking(false)?;
                    stream.set_nonblocking(false)?;
                    return Ok(Some(IpcStream { stream }));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        self.listener.set_nonblocking(false)?;
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    self.listener.set_nonblocking(false)?;
                    return Err(e);
                }
            }
        }
    }
}

/// The bound socket file's identity, so a host removes only its own file.
pub fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// Removes the host's socket file at shutdown, unless the path no longer
/// names the file this host bound.
pub fn remove_socket_file(path: &Path, bound: (u64, u64)) {
    if let Ok(current) = fs::symlink_metadata(path)
        && (current.dev(), current.ino()) == bound
    {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn platform_socket_limit_matches_sun_path() {
        let limit = max_socket_path_bytes();
        #[cfg(target_os = "macos")]
        assert_eq!(limit, 103);
        #[cfg(target_os = "linux")]
        assert_eq!(limit, 107);
        assert!(limit >= 96);

        // Verify the OS accepts a real UnixListener::bind right at the limit.
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let dir = fs::canonicalize(base.path()).unwrap();
        let prefix_len = dir.as_os_str().as_bytes().len() + 1; // + '/'
        assert!(prefix_len + 8 < limit);
        let pad = limit - prefix_len - ".sock".len();
        let exact = dir.join(format!("{}.sock", "a".repeat(pad)));
        assert_eq!(exact.as_os_str().as_bytes().len(), limit);
        let listener = IpcListener::bind(&exact).unwrap();
        let bound = socket_identity(&exact).unwrap();
        drop(listener);
        remove_socket_file(&exact, bound);
    }

    #[test]
    fn short_state_dir_binds_directly_and_deep_utf8_state_dir_relocates() {
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let short_state = fs::canonicalize(base.path()).unwrap().join("s");
        fs::create_dir_all(&short_state).unwrap();
        assert!(fits_socket_limit(&short_state.join(SOCKET_NAME)));
        assert_eq!(
            resolve_bind_socket(&short_state).unwrap(),
            short_state.join(SOCKET_NAME)
        );

        let deep_state = fs::canonicalize(base.path())
            .unwrap()
            .join("深层实验分析目录_单细胞测序结果验证")
            .join("nested_segment_".repeat(5))
            .join(".rho");
        fs::create_dir_all(&deep_state).unwrap();
        assert!(deep_state.as_os_str().as_bytes().len() > 140);
        assert!(!fits_socket_limit(&deep_state.join(SOCKET_NAME)));

        let relocated = resolve_bind_socket(&deep_state).unwrap();
        assert!(fits_socket_limit(&relocated), "{}", relocated.display());
        assert_eq!(
            relocated.file_name(),
            Some(OsStr::new(&short_socket_filename(&deep_state)))
        );
        let parent = relocated.parent().unwrap();
        let meta = fs::symlink_metadata(parent).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.uid(), current_euid());
        assert_eq!(meta.mode() & 0o777, 0o700);
    }

    #[test]
    fn verify_private_dir_rejects_symlinks_files_and_wide_permissions() {
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let euid = current_euid();

        let real_dir = base.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_private_dir(&real_dir, euid, false).is_err());
        verify_private_dir(&real_dir, euid, true).unwrap();
        assert_eq!(
            fs::symlink_metadata(&real_dir).unwrap().mode() & 0o777,
            0o700
        );
        verify_private_dir(&real_dir, euid, false).unwrap();

        let link = base.path().join("link");
        symlink(&real_dir, &link).unwrap();
        assert!(verify_private_dir(&link, euid, false).is_err());
        assert!(verify_private_dir(&link, euid, true).is_err());

        let file = base.path().join("plain");
        fs::write(&file, b"x").unwrap();
        assert!(verify_private_dir(&file, euid, false).is_err());
        assert!(verify_private_dir(&file, euid, true).is_err());
    }

    #[test]
    fn endpoint_metadata_validates_hash_and_trusted_dir() {
        let base = tempfile::tempdir_in("/tmp").unwrap();
        let deep_state = fs::canonicalize(base.path())
            .unwrap()
            .join("项目_".repeat(25))
            .join(".rho");
        fs::create_dir_all(&deep_state).unwrap();

        let relocated = resolve_bind_socket(&deep_state).unwrap();
        let bound = write_endpoint_metadata(&deep_state, &relocated, std::process::id()).unwrap();
        let meta_path = deep_state.join(ENDPOINT_METADATA_NAME);
        assert_eq!(
            fs::symlink_metadata(&meta_path).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            read_validated_endpoint_socket(&deep_state, current_euid()),
            Some(relocated.clone())
        );

        // Tampering with an untrusted directory or wrong hash must be ignored.
        let untrusted = base.path().join("evil.sock");
        fs::write(
            &meta_path,
            serde_json::to_vec(&EndpointMetadata {
                socket_path: untrusted,
                state_dir: deep_state.clone(),
                pid: 1,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_validated_endpoint_socket(&deep_state, current_euid()),
            None
        );

        // Even with tampered metadata, deterministic short-path fallback still finds the socket path.
        let candidates = resolve_socket_candidates(&deep_state.join(SOCKET_NAME));
        assert!(candidates.contains(&relocated), "{candidates:?}");

        // Overwrite with real metadata and confirm identity-guarded cleanup removes it.
        let bound2 = write_endpoint_metadata(&deep_state, &relocated, std::process::id()).unwrap();
        remove_endpoint_metadata(&deep_state, bound); // stale identity does not delete newer file
        assert!(meta_path.exists());
        remove_endpoint_metadata(&deep_state, bound2);
        assert!(!meta_path.exists());
    }
}
