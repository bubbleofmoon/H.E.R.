//! Guarded files: atomic replacement, link checks and gate opens under one durability rule.
//! An atomic write refuses a linked or non-file target, fsyncs a fresh sibling temporary file,
//! replaces the target, retries only Windows access/sharing/lock violations for at most one second,
//! then fsyncs the parent folder on Unix. Windows replaces with `MoveFileExW` and write-through; only
//! when that fails with access denied (a reader that allows deletion holds the target) does it fall
//! back to std's POSIX-semantics rename, which has no write-through and also replaces a read-only target.
#![allow(dead_code)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn current_start_stamp() -> u64 {
    static START: OnceLock<u64> = OnceLock::new();
    *START.get_or_init(|| {
        crate::process_identity::current_identity()
            .map(|identity| identity.start)
            .unwrap_or(0)
    })
}

#[cfg(test)]
thread_local! {
    pub(crate) static STEP_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&'static str) -> io::Result<()>>>> =
        std::cell::RefCell::new(None);
}

fn step(name: &'static str) -> io::Result<()> {
    #[cfg(test)]
    if let Some(result) = STEP_HOOK.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook(name))) {
        return result;
    }
    let _ = name;
    Ok(())
}

/// A symlink, or any Windows reparse point (junction, mount point, symlink).
pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

/// Open the final component itself, never a link's target:
/// `O_NOFOLLOW` on Unix, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows.
pub(crate) fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    options
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Open an existing gate only.
    Existing,
    /// Create the gate when it is missing.
    Create,
    /// Create with mode 0600; on Unix also require the caller's uid, a single hard link and no group/other access.
    Private,
}

#[derive(Debug)]
pub(crate) enum GateError {
    Open(io::Error),
    Redirected,
    Unsafe,
}

impl From<GateError> for io::Error {
    fn from(error: GateError) -> Self {
        match error {
            GateError::Open(error) => error,
            GateError::Redirected => {
                io::Error::new(io::ErrorKind::PermissionDenied, "gate is redirected")
            }
            GateError::Unsafe => io::Error::new(io::ErrorKind::PermissionDenied, "gate is unsafe"),
        }
    }
}

/// Open a lock/gate file read-write without truncation, refusing links and non-files.
/// The caller takes the OS lock and keeps the handle; gates are never replaced or unlinked.
pub(crate) fn open_gate(path: &Path, gate: Gate) -> Result<File, GateError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || is_link(&meta) {
                return Err(GateError::Redirected);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(GateError::Unsafe);
                }
                // SAFETY: geteuid has no preconditions.
                if gate == Gate::Private
                    && (meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0)
                {
                    return Err(GateError::Unsafe);
                }
            }
            #[cfg(windows)]
            {
                let mut ro_options = OpenOptions::new();
                ro_options.read(true);
                no_follow(&mut ro_options);
                match ro_options.open(path) {
                    Ok(ro) => {
                        let ro_meta = ro.metadata().map_err(GateError::Open)?;
                        if !ro_meta.is_file() || is_link(&ro_meta) {
                            return Err(GateError::Redirected);
                        }
                        if file_link_count(&ro).map_err(GateError::Open)? != 1 {
                            return Err(GateError::Unsafe);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(GateError::Open(error)),
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(GateError::Open(error)),
    }

    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(gate != Gate::Existing)
        .truncate(false);
    no_follow(&mut options);
    #[cfg(unix)]
    if gate == Gate::Private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(GateError::Open)?;
    let metadata = file.metadata().map_err(GateError::Open)?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(GateError::Redirected);
    }
    if file_link_count(&file).map_err(GateError::Open)? != 1 {
        return Err(GateError::Unsafe);
    }
    #[cfg(unix)]
    if gate == Gate::Private {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(GateError::Unsafe);
        }
    }
    Ok(file)
}

#[derive(Debug)]
pub(crate) enum Failure {
    Io {
        class: &'static str,
        error: io::Error,
    },
    Refused(String),
}

impl Failure {
    pub(crate) fn class(&self) -> &'static str {
        match self {
            Self::Io { class, .. } => class,
            Self::Refused(_) => "refused",
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io { class, error } => {
                write!(
                    f,
                    "class={class} kind={:?} os={:?}",
                    error.kind(),
                    error.raw_os_error()
                )
            }
            Self::Refused(message) => f.write_str(message),
        }
    }
}

impl From<Failure> for io::Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Io { error, .. } => error,
            Failure::Refused(message) => io::Error::new(io::ErrorKind::PermissionDenied, message),
        }
    }
}

fn io_failure(class: &'static str) -> impl FnOnce(io::Error) -> Failure {
    move |error| Failure::Io { class, error }
}

fn folder(target: &Path) -> &Path {
    target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[derive(Clone, Copy)]
enum Retry {
    Transient,
    Never,
}

fn check_target(target: &Path, retry: Retry) -> Result<(), Failure> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match fs::symlink_metadata(target) {
            Ok(metadata) if metadata.is_file() && !is_link(&metadata) => return Ok(()),
            Ok(_) => {
                return Err(Failure::Refused(
                    "guarded file target is a link or not a regular file".into(),
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if matches!(retry, Retry::Transient)
                    && transient(&error)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                return Err(Failure::Io {
                    class: "leaf/metadata",
                    error,
                })
            }
        }
    }
}

/// A fsynced sibling temporary file waiting to replace its target. Dropping it unpublished removes it.
pub(crate) struct Staged {
    temp: PathBuf,
    target: PathBuf,
    published: bool,
    retry: Retry,
}

/// An error after the rename leaves a visible replacement with uncertain durability.
pub(crate) enum CommitFailure {
    NotReplaced(Failure),
    Replaced(Failure),
}

/// Write `input` to a new sibling temporary file and fsync it. `unix_mode` sets the temporary
/// file's permissions on Unix (default: the process umask); Windows ignores it.
pub(crate) fn stage(
    target: &Path,
    input: &mut dyn Read,
    unix_mode: Option<u32>,
) -> Result<Staged, Failure> {
    stage_with(target, input, |temp| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        options.open(temp)
    })
}

/// Stage using an opener that must exclusively create the supplied temporary path.
pub(crate) fn stage_with(
    target: &Path,
    input: &mut dyn Read,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<Staged, Failure> {
    stage_using(target, input, open, Retry::Transient)
}

/// Plain file publication while holding authority. A sharing conflict must
/// release the caller's gates before any retry, including during staging.
pub(crate) fn stage_once(target: &Path, input: &mut dyn Read) -> Result<Staged, Failure> {
    stage_using(
        target,
        input,
        |temp| OpenOptions::new().write(true).create_new(true).open(temp),
        Retry::Never,
    )
}

fn stage_using(
    target: &Path,
    input: &mut dyn Read,
    open: impl FnOnce(&Path) -> io::Result<File>,
    retry: Retry,
) -> Result<Staged, Failure> {
    check_target(target, retry)?;
    let name = target
        .file_name()
        .ok_or_else(|| Failure::Refused("guarded file has no name".into()))?
        .to_string_lossy();
    let temp = folder(target).join(format!(
        ".{name}.her-tmp.{}.{}.{}.tmp",
        std::process::id(),
        current_start_stamp(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = open(&temp).map_err(io_failure("temp/create"))?;
    let staged = Staged {
        temp,
        target: target.to_path_buf(),
        published: false,
        retry,
    };
    let written = io::copy(input, &mut file)
        .map_err(io_failure("temp/write"))
        .and_then(|_| {
            step("temp/sync")
                .and_then(|()| file.sync_all())
                .map_err(io_failure("temp/sync"))
        });
    drop(file);
    written.map(|()| staged)
}

impl Staged {
    pub(crate) fn temp(&self) -> &Path {
        &self.temp
    }

    /// Publish a completed sibling without taking over a racing destination.
    /// A failed directory sync leaves the published file available for proof.
    pub(crate) fn publish_new_once(
        mut self,
        recheck: impl FnOnce(&Path, &Path) -> Result<(), String>,
    ) -> Result<(), Failure> {
        if !matches!(self.retry, Retry::Never)
            || self.temp == self.target
            || folder(&self.temp) != folder(&self.target)
        {
            return Err(Failure::Refused("invalid new-file staging pair".into()));
        }
        recheck(&self.temp, &self.target).map_err(Failure::Refused)?;
        rename_new(&self.temp, &self.target).map_err(io_failure("leaf/create"))?;
        self.published = true;
        sync_parent(&self.target)
    }

    /// Replace the target, then fsync its folder. `before_each` runs before every attempt and its
    /// refusal is never retried; normal staging retries only Windows access/sharing/lock violations for up to one second.
    /// A file opened by `stage_once` is attempted only once.
    pub(crate) fn commit(
        self,
        before_each: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), Failure> {
        self.commit_with_status(before_each)
            .map_err(|failure| match failure {
                CommitFailure::NotReplaced(error) | CommitFailure::Replaced(error) => error,
            })
    }

    pub(crate) fn commit_with_status(
        mut self,
        before_each: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), CommitFailure> {
        self.replace_checked(before_each)
            .map_err(CommitFailure::NotReplaced)?;
        self.published = true;
        sync_parent(&self.target).map_err(CommitFailure::Replaced)
    }

    fn replace_checked(
        &self,
        before_each: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), Failure> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            before_each().map_err(Failure::Refused)?;
            check_target(&self.target, self.retry)?;
            match step("leaf/replace").and_then(|()| replace(&self.temp, &self.target, self.retry))
            {
                Ok(()) => return Ok(()),
                Err(error)
                    if matches!(self.retry, Retry::Transient)
                        && transient(&error)
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(Failure::Io {
                        class: "leaf/replace",
                        error,
                    })
                }
            }
        }
    }
}

/// Retry the durability barrier after a replacement whose result was uncertain.
pub(crate) fn sync_parent(target: &Path) -> Result<(), Failure> {
    step("dir/sync")
        .and_then(|()| sync_directory(folder(target)))
        .map_err(io_failure("dir/sync"))
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

/// Stage and commit `bytes` with no caller checks between the steps.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    stage(path, &mut &bytes[..], None)?.commit(&mut || Ok::<(), String>(()))
}

/// Persist a folder's entries (Unix). Windows does nothing here: write-through covers only the
/// `MoveFileExW` replacement, not the POSIX-semantics fallback.
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

pub(crate) fn transient(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33 | 303))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn rename_new(temp: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(temp.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: Both checked sibling paths are NUL-free Unix byte strings with
    // owned terminators that live through this call. No destination is replaced.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(target_os = "linux", target_env = "musl"))]
fn rename_new(temp: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(temp.as_os_str().as_bytes())?;
    let to = CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: Invokes SYS_renameat2 with NUL-free owned C paths that live
    // through this call and RENAME_NOREPLACE so no destination is replaced.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD as libc::c_long,
            from.as_ptr(),
            libc::AT_FDCWD as libc::c_long,
            to.as_ptr(),
            libc::RENAME_NOREPLACE as libc::c_long,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(
    windows,
    all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))
)))]
fn rename_new(_temp: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive file publication unavailable",
    ))
}

#[cfg(windows)]
fn move_write_through(temp: &Path, target: &Path, replace_existing: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut flags = MOVEFILE_WRITE_THROUGH;
    if replace_existing {
        flags |= MOVEFILE_REPLACE_EXISTING;
    }
    // SAFETY: The same-directory paths are UTF-16 with owned terminating NULs.
    // Both vectors live through the synchronous call. No cross-volume copy is allowed.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn rename_new(temp: &Path, target: &Path) -> io::Result<()> {
    move_write_through(temp, target, false)
}

#[cfg(windows)]
fn replace(temp: &Path, target: &Path, retry: Retry) -> io::Result<()> {
    let error = match move_write_through(temp, target, true) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    if matches!(retry, Retry::Never) || error.raw_os_error() != Some(5) {
        return Err(error);
    }
    // ERROR_ACCESS_DENIED: std's rename retries with POSIX-semantics replacement, which succeeds
    // while readers that allow deletion still hold the old file. This path has no write-through
    // and also replaces a read-only target.
    step("leaf/fallback")?;
    fs::rename(temp, target)
}

#[cfg(not(windows))]
fn replace(temp: &Path, target: &Path, _retry: Retry) -> io::Result<()> {
    fs::rename(temp, target)
}

/// The hard links of an open file.
#[cfg(unix)]
pub(crate) fn file_link_count(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().map(|metadata| metadata.nlink())
}

/// The hard links of an open file.
#[cfg(windows)]
pub(crate) fn file_link_count(file: &File) -> io::Result<u64> {
    file_links_and_size(file).map(|(links, _)| links)
}

/// Inspect the size and link count on the same checked handle.
#[cfg(windows)]
pub(crate) fn file_links_and_size(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of this plain C struct.
    let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle stays open for the call and `information` is a valid, writable out pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let size = (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow);
    Ok((u64::from(information.nNumberOfLinks), size))
}

/// Volume and full file ID of the checked handle. ReFS uses all 128 bits.
#[cfg(windows)]
pub(crate) fn file_identity(file: &File) -> io::Result<(u64, u128)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the borrowed handle stays open and FileIdInfo writes exactly a FILE_ID_INFO.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

/// Ensure every component of `path` exists as a plain directory (never a symlink or reparse point).
pub(crate) fn ensure_plain_directory(path: &Path) -> Result<(), Failure> {
    for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if part.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(part) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(part) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Failure::Io {
                        class: "dir/create",
                        error,
                    })
                }
            },
            Err(error) => {
                return Err(Failure::Io {
                    class: "dir/inspect",
                    error,
                })
            }
        }
        let metadata = fs::symlink_metadata(part).map_err(io_failure("dir/inspect"))?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(Failure::Refused(
                "directory component is redirected or not a directory".into(),
            ));
        }
    }
    Ok(())
}

/// Read-only check that every existing ancestor of `path` is a plain directory (no links).
pub(crate) fn is_plain_directory(path: &Path) -> bool {
    let mut any = false;
    for part in path.ancestors() {
        if part.as_os_str().is_empty() {
            continue;
        }
        any = true;
        if !fs::symlink_metadata(part).is_ok_and(|meta| meta.is_dir() && !is_link(&meta)) {
            return false;
        }
    }
    any
}

/// Open an existing regular file without following links or reparse points; optionally require a single hard link.
pub(crate) fn open_no_follow_regular(path: &Path, single_link: bool) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    no_follow(&mut options);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    if single_link && file_link_count(&file)? != 1 {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok(Some(file))
}

/// Read at most `max` bytes from a regular file opened without following links or reparse points.
pub(crate) fn read_bounded_no_follow(
    path: &Path,
    max: u64,
    single_link: bool,
) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_no_follow_regular(path, single_link)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guarded file oversized",
        ));
    }
    Ok(Some(bytes))
}

/// Stage using `open` and atomically commit `target` with `before_each` revalidation.
pub(crate) fn publish_atomic_with(
    target: &Path,
    input: &mut dyn Read,
    open: impl FnOnce(&Path) -> io::Result<File>,
    before_each: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), Failure> {
    stage_with(target, input, open)?.commit(before_each)
}

fn parse_her_temp_name(name: &str) -> Option<(u32, u64)> {
    let inner = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let (target_name, rest) = inner.rsplit_once(".her-tmp.")?;
    if target_name.is_empty() {
        return None;
    }
    let mut parts = rest.split('.');
    let pid_str = parts.next()?;
    let start_str = parts.next()?;
    let seq_str = parts.next()?;
    if parts.next().is_some()
        || [pid_str, start_str, seq_str]
            .iter()
            .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    let start = start_str.parse::<u64>().ok()?;
    let _seq = seq_str.parse::<u64>().ok()?;
    Some((pid, start))
}

/// Remove stale HER atomic-write temporary files in `dir` whose owning process has exited.
pub(crate) fn sweep_stale_temps(dir: &Path) -> usize {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return 0;
    };
    if !dir_meta.is_dir() || is_link(&dir_meta) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some((pid, start)) = parse_her_temp_name(name) else {
            continue;
        };
        if pid == 0 || start == 0 {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || is_link(&meta) {
            continue;
        }
        match crate::process_identity::check_liveness(pid, start) {
            crate::process_identity::Liveness::Gone
            | crate::process_identity::Liveness::Mismatch(_) => {
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
            crate::process_identity::Liveness::Matches
            | crate::process_identity::Liveness::Unknown(_) => {}
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> tempfile::TempDir {
        let base = crate::install_root::development_root(std::env::temp_dir());
        tempfile::Builder::new()
            .prefix(&format!("her-guarded-{name}-"))
            .tempdir_in(base)
            .unwrap()
    }

    fn temps(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    struct Hook;
    impl Hook {
        fn set(hook: impl FnMut(&'static str) -> io::Result<()> + 'static) -> Self {
            STEP_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
            Hook
        }
    }
    impl Drop for Hook {
        fn drop(&mut self) {
            STEP_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    #[cfg(windows)]
    #[test]
    fn stage_once_keeps_a_read_only_target_on_access_denied() {
        let dir = temp_dir("one-attempt");
        let target = dir.path().join("old.json");
        fs::write(&target, b"old").unwrap();
        let original = fs::metadata(&target).unwrap().permissions();
        let mut locked = original.clone();
        locked.set_readonly(true);
        fs::set_permissions(&target, locked).unwrap();
        let staged = stage_once(&target, &mut &b"new"[..]).unwrap();
        let hook = Hook::set(|step| {
            if step == "leaf/fallback" {
                return Err(io::Error::other("unexpected second rename"));
            }
            Ok(())
        });
        let result = staged.commit(&mut || Ok(()));
        drop(hook);
        fs::set_permissions(&target, original).unwrap();
        assert!(
            matches!(result, Err(Failure::Io { class: "leaf/replace", error }) if error.raw_os_error() == Some(5))
        );
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(temps(dir.path()).is_empty());
    }

    #[test]
    fn write_atomic_syncs_the_file_then_replaces_then_syncs_the_folder() {
        let _dir = temp_dir("order");
        let dir = _dir.path();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let steps = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = steps.clone();
        let hook = Hook::set(move |step| {
            seen.borrow_mut().push(step);
            Ok(())
        });
        write_atomic(&path, b"new").unwrap();
        drop(hook);
        assert_eq!(*steps.borrow(), ["temp/sync", "leaf/replace", "dir/sync"]);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(temps(dir).is_empty());
    }

    #[test]
    fn a_failed_file_sync_keeps_the_old_file_and_no_temp() {
        let _dir = temp_dir("file-sync");
        let dir = _dir.path();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let hook = Hook::set(|step| {
            if step == "temp/sync" {
                Err(io::Error::other("injected"))
            } else {
                Ok(())
            }
        });
        let error = write_atomic(&path, b"new").unwrap_err();
        drop(hook);
        assert_eq!(error.class(), "temp/sync", "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(temps(dir).is_empty());
    }

    #[test]
    fn a_failed_folder_sync_is_reported_after_publication() {
        let _dir = temp_dir("dir-sync");
        let dir = _dir.path();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let hook = Hook::set(|step| {
            if step == "dir/sync" {
                Err(io::Error::other("injected"))
            } else {
                Ok(())
            }
        });
        let error = write_atomic(&path, b"new").unwrap_err();
        drop(hook);
        assert_eq!(error.class(), "dir/sync", "{error}");
        assert_eq!(
            fs::read(&path).unwrap(),
            b"new",
            "the replacement is already published"
        );
        assert!(temps(dir).is_empty());
    }

    #[test]
    fn a_directory_target_is_refused() {
        let _dir = temp_dir("dir-target");
        let dir = _dir.path();
        fs::create_dir(dir.join("state.json")).unwrap();
        let error = write_atomic(&dir.join("state.json"), b"new").unwrap_err();
        assert_eq!(error.class(), "refused", "{error}");
        assert!(temps(dir).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_target_is_refused_and_its_target_left_alone() {
        let _dir = temp_dir("linked");
        let dir = _dir.path();
        let _outside_dir = temp_dir("linked-outside");
        let outside_dir = _outside_dir.path();
        let outside = outside_dir.join("real.json");
        fs::write(&outside, b"outside").unwrap();
        let path = dir.join("state.json");
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let error = write_atomic(&path, b"new").unwrap_err();
        assert_eq!(error.class(), "refused", "{error}");
        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        assert!(temps(dir).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn gates_refuse_links_and_private_gates_refuse_shared_inodes() {
        use std::os::unix::fs::PermissionsExt;
        let _dir = temp_dir("gates");
        let dir = _dir.path();
        let gate = dir.join("a.lock");
        assert!(
            matches!(open_gate(&gate, Gate::Existing), Err(GateError::Open(e)) if e.kind() == io::ErrorKind::NotFound)
        );
        open_gate(&gate, Gate::Create).unwrap();
        open_gate(&gate, Gate::Existing).unwrap();
        let link = dir.join("link.lock");
        std::os::unix::fs::symlink(&gate, &link).unwrap();
        assert!(
            open_gate(&link, Gate::Create).is_err(),
            "a linked gate is never followed"
        );
        let private = dir.join("private.lock");
        open_gate(&private, Gate::Private).unwrap();
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::hard_link(&private, dir.join("alias.lock")).unwrap();
        assert!(matches!(
            open_gate(&private, Gate::Private),
            Err(GateError::Unsafe)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_private_gate_refuses_a_group_or_world_accessible_file() {
        use std::os::unix::fs::PermissionsExt;
        let _dir = temp_dir("private-mode");
        let dir = _dir.path();
        let gate = dir.join("mode.lock");
        fs::write(&gate, b"").unwrap();
        fs::set_permissions(&gate, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            open_gate(&gate, Gate::Private),
            Err(GateError::Unsafe)
        ));
        fs::set_permissions(&gate, fs::Permissions::from_mode(0o600)).unwrap();
        open_gate(&gate, Gate::Private).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_target_replaced_by_a_link_after_staging_is_refused_at_commit() {
        let _dir = temp_dir("commit-link");
        let dir = _dir.path();
        let _outside_dir = temp_dir("commit-link-outside");
        let outside_dir = _outside_dir.path();
        let outside = outside_dir.join("real.json");
        fs::write(&outside, b"outside").unwrap();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let staged = stage(&path, &mut &b"new"[..], None).unwrap();
        let temp = staged.temp().to_path_buf();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let error = staged.commit(&mut || Ok::<(), String>(())).unwrap_err();
        assert_eq!(error.class(), "refused", "{error}");
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself stays"
        );
        assert_eq!(
            fs::read(&outside).unwrap(),
            b"outside",
            "the link target is untouched"
        );
        assert!(!temp.exists(), "the staged temporary file is removed");
        assert!(temps(dir).is_empty());
    }

    #[test]
    fn a_before_each_refusal_is_not_retried_and_leaves_no_temp() {
        let _dir = temp_dir("before-each");
        let dir = _dir.path();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let staged = stage(&path, &mut &b"new"[..], None).unwrap();
        let calls = std::cell::Cell::new(0u32);
        let error = staged
            .commit(&mut || {
                calls.set(calls.get() + 1);
                Err("refused by caller".to_string())
            })
            .unwrap_err();
        assert_eq!(error.class(), "refused", "{error}");
        assert_eq!(calls.get(), 1, "a refusal is never retried");
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(temps(dir).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_reader_that_allows_deletion_does_not_block_replacement() {
        let _dir = temp_dir("shared-reader");
        let dir = _dir.path();
        let path = dir.join("state.json");
        fs::write(&path, b"old").unwrap();
        let reader = File::open(&path).unwrap();
        write_atomic(&path, b"new").unwrap();
        drop(reader);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(temps(dir).is_empty());
    }

    #[test]
    fn ensure_and_is_plain_directory_create_and_verify_folders() {
        let _dir = temp_dir("plain-dir");
        let dir = _dir.path();
        let nested = dir.join("a").join("b");
        assert!(!is_plain_directory(&nested));
        ensure_plain_directory(&nested).unwrap();
        assert!(nested.is_dir());
        assert!(is_plain_directory(&nested));
        let file = dir.join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        assert!(ensure_plain_directory(&file.join("child")).is_err());
        assert!(!is_plain_directory(&file.join("child")));
    }

    #[test]
    fn open_and_read_bounded_no_follow_handles_missing_oversized_and_publish() {
        let _dir = temp_dir("bounded-read");
        let dir = _dir.path();
        let missing = dir.join("missing.bin");
        assert!(open_no_follow_regular(&missing, true).unwrap().is_none());
        assert!(read_bounded_no_follow(&missing, 16, true)
            .unwrap()
            .is_none());

        let target = dir.join("data.bin");
        publish_atomic_with(
            &target,
            &mut &b"hello world"[..],
            |temp| OpenOptions::new().write(true).create_new(true).open(temp),
            &mut || Ok(()),
        )
        .unwrap();
        assert_eq!(
            read_bounded_no_follow(&target, 11, true).unwrap(),
            Some(b"hello world".to_vec())
        );
        let oversized = read_bounded_no_follow(&target, 10, true).unwrap_err();
        assert_eq!(oversized.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn open_no_follow_regular_refuses_symlinks_and_shared_hard_links() {
        let _dir = temp_dir("no-follow-unix");
        let dir = _dir.path();
        let real = dir.join("real.txt");
        fs::write(&real, b"secret").unwrap();
        let sym = dir.join("sym.txt");
        std::os::unix::fs::symlink(&real, &sym).unwrap();
        assert!(open_no_follow_regular(&sym, false).is_err());
        let alias = dir.join("alias.txt");
        fs::hard_link(&real, &alias).unwrap();
        assert!(open_no_follow_regular(&real, false).unwrap().is_some());
        assert!(open_no_follow_regular(&real, true).is_err());
    }

    #[test]
    fn open_gate_refuses_hard_linked_file_across_variants() {
        let _dir = temp_dir("gate-hard-link");
        let dir = _dir.path();
        let victim = dir.join("victim.dat");
        fs::write(&victim, b"victim-data").unwrap();
        let gate = dir.join("gate.lock");
        fs::hard_link(&victim, &gate).unwrap();

        for variant in [Gate::Create, Gate::Existing, Gate::Private] {
            let err = open_gate(&gate, variant).unwrap_err();
            assert!(
                matches!(err, GateError::Unsafe),
                "expected GateError::Unsafe for {variant:?}, got {err:?}"
            );
        }

        assert_eq!(fs::read(&victim).unwrap(), b"victim-data");
        let probe = File::open(&victim).unwrap();
        assert!(probe.try_lock().is_ok());
        drop(probe);

        let private = dir.join("private.lock");
        drop(open_gate(&private, Gate::Private).unwrap());
        fs::hard_link(&private, dir.join("private-alias.lock")).unwrap();
        assert!(matches!(
            open_gate(&private, Gate::Private),
            Err(GateError::Unsafe)
        ));
    }

    #[test]
    fn stage_uses_her_tmp_pid_start_seq_naming() {
        let _dir = temp_dir("stage-name");
        let dir = _dir.path();
        let target = dir.join("state.json");
        let staged = stage(&target, &mut &b"hello"[..], None).unwrap();
        let temp_name = staged
            .temp()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(temp_name.starts_with(".state.json.her-tmp."));
        assert!(temp_name.ends_with(".tmp"));
        let me = crate::process_identity::current_identity().unwrap();
        let parsed = parse_her_temp_name(&temp_name).expect("staged temp name must parse");
        assert_eq!(parsed, (me.pid, me.start));
    }

    #[test]
    fn sweep_stale_temps_removes_dead_pid_temps_and_preserves_live_non_her_and_links() {
        let _dir = temp_dir("sweep-stale");
        let dir = _dir.path();
        let _outside = temp_dir("sweep-outside");
        let outside = _outside.path();
        let outside_keep = outside.join("keep.txt");
        fs::write(&outside_keep, b"keep").unwrap();

        let me = crate::process_identity::current_identity().expect("own process identity");
        let mut child =
            crate::subprocess::command_without_console(std::env::current_exe().unwrap())
                .arg("--help")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();

        let dead_temp = dir.join(format!(".state.json.her-tmp.{dead_pid}.{}.0.tmp", me.start));
        let mismatch_temp = dir.join(format!(
            ".state.json.her-tmp.{}.{}.1.tmp",
            me.pid,
            me.start.wrapping_add(1).max(1)
        ));
        let live_temp = dir.join(format!(".state.json.her-tmp.{}.{}.2.tmp", me.pid, me.start));
        let zero_start_temp = dir.join(format!(".state.json.her-tmp.{dead_pid}.0.3.tmp"));
        let non_her_temp = dir.join(format!(".state.json.{dead_pid}.0.tmp"));
        let plain_temp = dir.join("other.tmp");
        let empty_name_temp = dir.join(format!(".her-tmp.{dead_pid}.{}.4.tmp", me.start));

        for path in [
            &dead_temp,
            &mismatch_temp,
            &live_temp,
            &zero_start_temp,
            &non_her_temp,
            &plain_temp,
            &empty_name_temp,
        ] {
            fs::write(path, b"tmp").unwrap();
        }

        let linked_entry = dir.join(format!(".linked.her-tmp.{dead_pid}.{}.5.tmp", me.start));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_keep, &linked_entry).unwrap();
        #[cfg(windows)]
        {
            let out = crate::subprocess::command_without_console("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&linked_entry)
                .arg(outside)
                .output()
                .unwrap();
            assert!(out.status.success(), "mklink /J entry failed: {out:?}");
        }

        let removed = sweep_stale_temps(dir);
        assert_eq!(
            removed, 2,
            "expected dead-pid and mismatched-start temps removed"
        );
        assert!(!dead_temp.exists(), "dead-pid HER temp must be removed");
        assert!(
            !mismatch_temp.exists(),
            "mismatched-start HER temp must be removed"
        );
        assert!(live_temp.exists(), "live-pid HER temp must be preserved");
        assert!(
            zero_start_temp.exists(),
            "start==0 HER temp must fail closed"
        );
        assert!(non_her_temp.exists(), "non-HER .tmp must be preserved");
        assert!(plain_temp.exists(), "plain .tmp must be preserved");
        assert!(
            empty_name_temp.exists(),
            "empty-target-name .tmp must be preserved"
        );
        assert!(
            fs::symlink_metadata(&linked_entry).is_ok(),
            "symlink/reparse temp entry must be preserved"
        );
        assert_eq!(fs::read(&outside_keep).unwrap(), b"keep");

        // Passing a symlink/junction directory to sweep_stale_temps must refuse and return 0.
        let outside_stale = outside.join(format!(".target.her-tmp.{dead_pid}.{}.6.tmp", me.start));
        fs::write(&outside_stale, b"stale").unwrap();
        let linked_dir = dir.join("linked-dir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside, &linked_dir).unwrap();
        #[cfg(windows)]
        {
            let out = crate::subprocess::command_without_console("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&linked_dir)
                .arg(outside)
                .output()
                .unwrap();
            assert!(out.status.success(), "mklink /J dir failed: {out:?}");
        }
        assert_eq!(sweep_stale_temps(&linked_dir), 0);
        assert!(outside_stale.exists());
    }

    #[test]
    fn publish_new_once_accepts_bare_relative_parent() {
        let dir = PathBuf::from(format!("bare-parent-{}", std::process::id()));
        let temp = Path::new("./.bare-target.her-tmp.1.1.1.tmp");
        let target = Path::new("bare-target");
        // Verify publish_new_once passes the parent check for bare relative target
        // and "./<temp>" without touching the process working directory.
        let mut rechecked = false;
        let matching = Staged {
            temp: temp.to_path_buf(),
            target: target.to_path_buf(),
            published: true,
            retry: Retry::Never,
        };
        let result = matching.publish_new_once(|_, _| {
            rechecked = true;
            Err("stop-before-rename".into())
        });
        assert!(rechecked, "parent check rejected bare relative target");
        assert!(matches!(result, Err(Failure::Refused(msg)) if msg == "stop-before-rename"));
        let mismatched = Staged {
            temp: dir.join(".bare-target.tmp"),
            target: target.to_path_buf(),
            published: true,
            retry: Retry::Never,
        };
        assert!(matches!(
            mismatched.publish_new_once(|_, _| Ok(())),
            Err(Failure::Refused(msg)) if msg == "invalid new-file staging pair"
        ));
    }
}
