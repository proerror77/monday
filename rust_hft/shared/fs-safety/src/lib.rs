//! Foundational zero-network, zero-async filesystem safety primitives.
//!
//! All filesystem syscalls (`openat`, `statat`, `linkat`, `renameat_with`, `fadvise`)
//! execute through safe `rustix` wrappers with explicit `O_CLOEXEC`, `O_NOFOLLOW`, and
//! `O_NONBLOCK` flags so callers avoid FIFO hangs, symlink races, fixed `.tmp` wedges,
//! unbounded reads, and stack-allocated I/O buffers.

#![deny(unsafe_code)]

pub mod process;

pub use process::{getegid, geteuid, getrusage, ResourceUsage, ResourceUsageScope};

use rustix::fs::{self as rfs, AtFlags, Mode, OFlags, CWD};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;
use thiserror::Error;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const SHA256_BUFFER_BYTES: usize = 64 * 1024;

/// Errors returned by `hft-fs-safety` operations.
#[derive(Debug, Error)]
pub enum FsSafetyError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("path has no parent directory: {}", .0.display())]
    PathMissingParent(PathBuf),
    #[error("path must be absolute: {}", .0.display())]
    PathNotAbsolute(PathBuf),
    #[error("invalid path component: {}", .0.display())]
    PathInvalidComponent(PathBuf),
    #[error("refusing symbolic link: {}", .0.display())]
    SymlinkRejected(PathBuf),
    #[error("path is not a regular file: {}", .0.display())]
    NotRegularFile(PathBuf),
    #[error("path is not a directory: {}", .0.display())]
    NotDirectory(PathBuf),
    #[error("destination already exists: {}", .0.display())]
    AlreadyExists(PathBuf),
    #[error("file {} exceeds maximum size of {max_bytes} bytes", .path.display())]
    SizeLimitExceeded { path: PathBuf, max_bytes: u64 },
    #[error("directory identity changed during operation: {}", .0.display())]
    DirectoryIdentityChanged(PathBuf),
    #[error("unsupported platform operation: {0}")]
    UnsupportedPlatform(&'static str),
}

impl FsSafetyError {
    /// Returns `true` if this error represents an existing target (`EEXIST`).
    pub fn is_already_exists(&self) -> bool {
        match self {
            Self::AlreadyExists(_) => true,
            Self::Io { source, .. } => source.kind() == io::ErrorKind::AlreadyExists,
            _ => false,
        }
    }

    fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

/// Policy controlling permissions, durability, parent creation, and symlink checks for atomic writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritePolicy {
    pub mode: u32,
    pub sync_parent: bool,
    pub create_parent: bool,
    pub reject_symlink: bool,
}

impl Default for WritePolicy {
    fn default() -> Self {
        Self {
            mode: 0o600,
            sync_parent: true,
            create_parent: false,
            reject_symlink: true,
        }
    }
}

impl WritePolicy {
    pub const fn with_mode(mut self, mode: u32) -> Self {
        self.mode = mode;
        self
    }

    pub const fn with_sync_parent(mut self, sync_parent: bool) -> Self {
        self.sync_parent = sync_parent;
        self
    }

    pub const fn with_create_parent(mut self, create_parent: bool) -> Self {
        self.create_parent = create_parent;
        self
    }

    pub const fn with_reject_symlink(mut self, reject_symlink: bool) -> Self {
        self.reject_symlink = reject_symlink;
        self
    }
}

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Stream-hash a file with a 64 KiB heap buffer (never a large stack array).
pub fn sha256_file(path: &Path) -> Result<String, FsSafetyError> {
    let mut file = File::open(path)
        .map_err(|error| FsSafetyError::io(format!("open {} for sha256", path.display()), error))?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; SHA256_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            FsSafetyError::io(format!("read {} for sha256", path.display()), error)
        })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex::encode(digest.finalize()))
}

/// Fsync the parent directory of `path` to make renames/links durable.
pub fn sync_parent_dir(path: &Path) -> Result<(), FsSafetyError> {
    let parent = resolve_parent_dir(path)?;
    let dir = open_dir_for_sync(parent)?;
    dir.sync_all().map_err(|error| {
        FsSafetyError::io(format!("sync parent directory {}", parent.display()), error)
    })
}

fn open_dir_for_sync(dir: &Path) -> Result<File, FsSafetyError> {
    let fd = rfs::openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .map_err(|errno| {
        FsSafetyError::io(
            format!("open parent directory {}", dir.display()),
            io::Error::from(errno),
        )
    })?;
    Ok(File::from(fd))
}

fn resolve_parent_dir(path: &Path) -> Result<&Path, FsSafetyError> {
    let Some(parent) = path.parent() else {
        return Err(FsSafetyError::PathMissingParent(path.to_path_buf()));
    };
    if parent.as_os_str().is_empty() {
        Ok(Path::new("."))
    } else {
        Ok(parent)
    }
}

/// Verify that `path` is not a symbolic link if it already exists.
pub fn ensure_not_symlink(path: &Path) -> Result<(), FsSafetyError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(FsSafetyError::SymlinkRejected(path.to_path_buf()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(FsSafetyError::io(
            format!("inspect {}", path.display()),
            error,
        )),
    }
}

/// Ensure every component of `path` is a real (non-symlink) directory, creating missing ones.
///
/// On macOS, root-level system aliases `/tmp` and `/var` are normalized before walking
/// application-controlled components.
pub fn ensure_real_directory(path: &Path) -> Result<(), FsSafetyError> {
    let absolute_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| FsSafetyError::io("resolve current directory", error))?
            .join(path)
    };
    let normalized = normalize_platform_root_alias(&absolute_path)?;
    ensure_real_directory_at(&normalized)
}

/// Returns `true` if `component` is a known macOS root-level symlink alias (`/tmp` or `/var`).
pub fn is_platform_root_alias(component: &OsStr) -> bool {
    #[cfg(target_os = "macos")]
    {
        component == OsStr::new("tmp") || component == OsStr::new("var")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = component;
        false
    }
}

fn normalize_platform_root_alias(path: &Path) -> Result<PathBuf, FsSafetyError> {
    let mut normalized = PathBuf::new();
    let mut resolved_root_component = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => normalized.push(".."),
            Component::Normal(component) if !resolved_root_component => {
                let root_component = normalized.join(component);
                normalized = if is_platform_root_alias(component) {
                    match fs::symlink_metadata(&root_component) {
                        Ok(metadata) if metadata.file_type().is_symlink() => {
                            fs::canonicalize(&root_component).map_err(|error| {
                                FsSafetyError::io(
                                    format!(
                                        "resolve platform root alias {}",
                                        root_component.display()
                                    ),
                                    error,
                                )
                            })?
                        }
                        Ok(_) | Err(_) => root_component,
                    }
                } else {
                    root_component
                };
                resolved_root_component = true;
            }
            Component::Normal(component) => {
                normalized.push(component);
                resolved_root_component = true;
            }
        }
    }
    Ok(normalized)
}

fn ensure_real_directory_at(path: &Path) -> Result<(), FsSafetyError> {
    if let Some(parent) = path.parent().filter(|parent| *parent != path) {
        ensure_real_directory_at(parent)?;
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(FsSafetyError::io(
                        format!("create directory {}", path.display()),
                        error,
                    ));
                }
            }
            fs::symlink_metadata(path).map_err(|error| {
                FsSafetyError::io(format!("inspect directory {}", path.display()), error)
            })?
        }
        Err(error) => {
            return Err(FsSafetyError::io(
                format!("inspect directory {}", path.display()),
                error,
            ));
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(FsSafetyError::SymlinkRejected(path.to_path_buf()));
    }
    if !metadata.is_dir() {
        return Err(FsSafetyError::NotDirectory(path.to_path_buf()));
    }
    Ok(())
}

/// Allocate a private unique `NamedTempFile` in `path`'s parent directory.
///
/// The temporary file is unlinked automatically on `Drop` if not persisted, preventing
/// stale `.tmp` wedges after crashes or errors.
pub fn create_temp_sibling(
    path: &Path,
    prefix: &str,
    policy: WritePolicy,
) -> Result<NamedTempFile, FsSafetyError> {
    let parent = resolve_parent_dir(path)?;
    if policy.create_parent {
        ensure_real_directory(parent)?;
    } else if policy.reject_symlink {
        verify_existing_dir_no_symlink(parent)?;
    }
    let file = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|error| {
            FsSafetyError::io(
                format!("create private temporary file in {}", parent.display()),
                error,
            )
        })?;
    #[cfg(unix)]
    {
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(policy.mode))
            .map_err(|error| {
                FsSafetyError::io(
                    format!("set permissions {:o} on temporary file", policy.mode),
                    error,
                )
            })?;
    }
    Ok(file)
}

fn verify_existing_dir_no_symlink(parent: &Path) -> Result<(), FsSafetyError> {
    let metadata = fs::symlink_metadata(parent).map_err(|error| {
        FsSafetyError::io(
            format!("inspect parent directory {}", parent.display()),
            error,
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(FsSafetyError::SymlinkRejected(parent.to_path_buf()));
    }
    if !metadata.is_dir() {
        return Err(FsSafetyError::NotDirectory(parent.to_path_buf()));
    }
    Ok(())
}

fn temp_prefix_for(path: &Path) -> String {
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && name.len() <= 64)
        .unwrap_or("atomic");
    format!(".{stem}.")
}

/// Atomically write `bytes` to `path`, replacing any existing regular file.
///
/// Uses a unique `NamedTempFile` with automatic `Drop` cleanup, applies `policy.mode`,
/// syncs file contents, persists via atomic rename, and optionally syncs the parent dir.
pub fn write_atomic_replace(
    path: &Path,
    bytes: &[u8],
    policy: WritePolicy,
) -> Result<(), FsSafetyError> {
    if policy.reject_symlink {
        ensure_not_symlink(path)?;
    }
    let mut temp = create_temp_sibling(path, &temp_prefix_for(path), policy)?;
    temp.as_file_mut().write_all(bytes).map_err(|error| {
        FsSafetyError::io(format!("write temporary for {}", path.display()), error)
    })?;
    temp.as_file().sync_all().map_err(|error| {
        FsSafetyError::io(format!("sync temporary for {}", path.display()), error)
    })?;
    if policy.reject_symlink {
        ensure_not_symlink(path)?;
    }
    temp.persist(path).map_err(|error| {
        FsSafetyError::io(
            format!("atomically persist {}", path.display()),
            error.error,
        )
    })?;
    if policy.sync_parent {
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// Atomically write `bytes` to `path`, failing with [`FsSafetyError::AlreadyExists`] if
/// `path` already exists (never clobbering an existing file or symlink).
pub fn write_atomic_noclobber(
    path: &Path,
    bytes: &[u8],
    policy: WritePolicy,
) -> Result<(), FsSafetyError> {
    if policy.reject_symlink {
        ensure_not_symlink(path)?;
    }
    let mut temp = create_temp_sibling(path, &temp_prefix_for(path), policy)?;
    temp.as_file_mut().write_all(bytes).map_err(|error| {
        FsSafetyError::io(format!("write temporary for {}", path.display()), error)
    })?;
    temp.as_file().sync_all().map_err(|error| {
        FsSafetyError::io(format!("sync temporary for {}", path.display()), error)
    })?;
    let temp_path = temp.into_temp_path();
    rename_noreplace(&temp_path, path, policy.sync_parent)?;
    // The rename moved the temporary inode into `path`; disarm TempPath's Drop unlink.
    let _ = temp_path.keep();
    Ok(())
}

/// Atomically serialize `value` as compact JSON with trailing newline and write via
/// [`write_atomic_replace`].
pub fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    policy: WritePolicy,
) -> Result<(), FsSafetyError> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    write_atomic_replace(path, &bytes, policy)
}

struct BoundedWriter<W> {
    inner: W,
    remaining: u64,
    max_bytes: u64,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let allowed = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        if allowed == 0 && !buffer.is_empty() {
            return Err(io::Error::other(format!(
                "serialized JSON exceeds maximum {} bytes",
                self.max_bytes
            )));
        }
        let written = self.inner.write(&buffer[..allowed])?;
        self.remaining = self
            .remaining
            .saturating_sub(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Atomically serialize `value` as pretty JSON with a hard output byte bound.
pub fn write_json_pretty_atomic_bounded<T: Serialize>(
    path: &Path,
    value: &T,
    max_bytes: u64,
    policy: WritePolicy,
) -> Result<(), FsSafetyError> {
    if policy.reject_symlink {
        ensure_not_symlink(path)?;
    }
    let mut temp = create_temp_sibling(path, ".monday-json-", policy)?;
    serde_json::to_writer_pretty(
        BoundedWriter {
            inner: temp.as_file_mut(),
            remaining: max_bytes,
            max_bytes,
        },
        value,
    )?;
    temp.as_file().sync_all().map_err(|error| {
        FsSafetyError::io(format!("sync temporary JSON for {}", path.display()), error)
    })?;
    if policy.reject_symlink {
        ensure_not_symlink(path)?;
    }
    temp.persist(path).map_err(|error| {
        FsSafetyError::io(
            format!("atomically persist JSON to {}", path.display()),
            error.error,
        )
    })?;
    if policy.sync_parent {
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// Atomically rename `source` to `target` without replacing an existing `target`.
///
/// Uses safe `rustix::fs::renameat_with(..., RenameFlags::NOREPLACE)` on both Linux
/// (`renameat2`/`RENAME_NOREPLACE`) and macOS (`renameatx_np`/`RENAME_EXCL`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn rename_noreplace(
    source: &Path,
    target: &Path,
    sync_parent: bool,
) -> Result<(), FsSafetyError> {
    match rfs::renameat_with(CWD, source, CWD, target, rfs::RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(errno) if errno == rustix::io::Errno::EXIST => {
            return Err(FsSafetyError::AlreadyExists(target.to_path_buf()));
        }
        Err(errno) => {
            return Err(FsSafetyError::io(
                format!(
                    "no-clobber rename {} -> {}",
                    source.display(),
                    target.display()
                ),
                io::Error::from(errno),
            ));
        }
    }
    if sync_parent {
        sync_parent_dir(target)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn rename_noreplace(
    _source: &Path,
    _target: &Path,
    _sync_parent: bool,
) -> Result<(), FsSafetyError> {
    Err(FsSafetyError::UnsupportedPlatform(
        "atomic no-clobber rename requires Linux or macOS",
    ))
}

/// Open an absolute canonical directory step-by-step from `/` with `O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC`.
///
/// Verifies that no intermediate component is a symlink and that the bound directory's
/// `(dev, ino)` identity matches `path` both before and after canonicalization.
pub fn open_bound_dir(path: &Path) -> Result<File, FsSafetyError> {
    if !path.is_absolute() {
        return Err(FsSafetyError::PathNotAbsolute(path.to_path_buf()));
    }
    let root_fd = rfs::openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|errno| FsSafetyError::io("open root directory /", io::Error::from(errno)))?;
    let mut directory = File::from(root_fd);
    for component in path.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(name) => {
                let next_fd = rfs::openat(
                    &directory,
                    name,
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|errno| {
                    if (errno == rustix::io::Errno::LOOP || errno == rustix::io::Errno::NOTDIR)
                        && fs::symlink_metadata(path)
                            .is_ok_and(|meta| meta.file_type().is_symlink())
                    {
                        return FsSafetyError::SymlinkRejected(path.to_path_buf());
                    }
                    FsSafetyError::io(
                        format!("bind directory {}", path.display()),
                        io::Error::from(errno),
                    )
                })?;
                directory = File::from(next_fd);
            }
            _ => return Err(FsSafetyError::PathInvalidComponent(path.to_path_buf())),
        }
    }
    verify_bound_dir(path, &directory)?;
    Ok(directory)
}

/// Re-verify that `directory` still matches the canonical, non-symlink identity of `path`.
pub fn verify_bound_dir(path: &Path, directory: &File) -> Result<(), FsSafetyError> {
    let before = fs::symlink_metadata(path)
        .map_err(|error| FsSafetyError::io(format!("stat {}", path.display()), error))?;
    let canonical = fs::canonicalize(path)
        .map_err(|error| FsSafetyError::io(format!("canonicalize {}", path.display()), error))?;
    let after = fs::symlink_metadata(path)
        .map_err(|error| FsSafetyError::io(format!("stat {}", path.display()), error))?;
    let bound = directory
        .metadata()
        .map_err(|error| FsSafetyError::io(format!("fstat {}", path.display()), error))?;
    if before.file_type().is_symlink()
        || !before.is_dir()
        || after.file_type().is_symlink()
        || !after.is_dir()
        || canonical != path
    {
        return Err(FsSafetyError::DirectoryIdentityChanged(path.to_path_buf()));
    }
    #[cfg(unix)]
    if (before.dev(), before.ino()) != (bound.dev(), bound.ino())
        || (after.dev(), after.ino()) != (bound.dev(), bound.ino())
    {
        return Err(FsSafetyError::DirectoryIdentityChanged(path.to_path_buf()));
    }
    Ok(())
}

fn validate_single_component(name: &OsStr) -> Result<(), FsSafetyError> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(FsSafetyError::PathInvalidComponent(PathBuf::from(name))),
    }
}

/// Open a regular file relative to a bound directory `dir` using
/// `O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK` and verify `is_file()`.
///
/// Using `O_NONBLOCK` guarantees that opening a named pipe (FIFO) never blocks the thread
/// before the regular-file check rejects it.
pub fn open_regular_at(dir: &File, name: &OsStr) -> Result<File, FsSafetyError> {
    validate_single_component(name)?;
    let fd = rfs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|errno| {
        if errno == rustix::io::Errno::LOOP {
            FsSafetyError::SymlinkRejected(PathBuf::from(name))
        } else {
            FsSafetyError::io(
                format!("open regular file {}", Path::new(name).display()),
                io::Error::from(errno),
            )
        }
    })?;
    let file = File::from(fd);
    let metadata = file.metadata().map_err(|error| {
        FsSafetyError::io(
            format!("fstat regular file {}", Path::new(name).display()),
            error,
        )
    })?;
    if !metadata.is_file() {
        return Err(FsSafetyError::NotRegularFile(PathBuf::from(name)));
    }
    Ok(file)
}

/// Inspect a direct entry in `dir` without following symlinks (`fstatat` + `AT_SYMLINK_NOFOLLOW`).
///
/// Returns `Ok(None)` if the entry does not exist (`ENOENT`).
pub fn stat_at_nofollow(dir: &File, name: &OsStr) -> Result<Option<rfs::Stat>, FsSafetyError> {
    validate_single_component(name)?;
    match rfs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(errno) if errno == rustix::io::Errno::NOENT => Ok(None),
        Err(errno) => Err(FsSafetyError::io(
            format!("stat entry {}", Path::new(name).display()),
            io::Error::from(errno),
        )),
    }
}

/// Read a regular file relative to `dir` with a hard byte bound and `O_NONBLOCK` FIFO protection.
pub fn read_regular_at(
    dir: &File,
    name: &OsStr,
    max_bytes: u64,
) -> Result<(Vec<u8>, Metadata), FsSafetyError> {
    let file = open_regular_at(dir, name)?;
    let metadata = file.metadata().map_err(|error| {
        FsSafetyError::io(format!("fstat {}", Path::new(name).display()), error)
    })?;
    if metadata.len() > max_bytes {
        return Err(FsSafetyError::SizeLimitExceeded {
            path: PathBuf::from(name),
            max_bytes,
        });
    }
    let bytes = read_bounded_from_file(&file, Path::new(name), max_bytes, metadata.len())?;
    Ok((bytes, metadata))
}

/// Open and read a regular file at `path` enforcing `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`,
/// regular-file verification, and a strict `max_bytes` upper bound.
pub fn read_bound_regular(path: &Path, max_bytes: u64) -> Result<Vec<u8>, FsSafetyError> {
    let fd = rfs::openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|errno| {
        if errno == rustix::io::Errno::LOOP {
            FsSafetyError::SymlinkRejected(path.to_path_buf())
        } else {
            FsSafetyError::io(
                format!("open regular file {}", path.display()),
                io::Error::from(errno),
            )
        }
    })?;
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|error| FsSafetyError::io(format!("fstat {}", path.display()), error))?;
    if !metadata.is_file() {
        return Err(FsSafetyError::NotRegularFile(path.to_path_buf()));
    }
    if metadata.len() > max_bytes {
        return Err(FsSafetyError::SizeLimitExceeded {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    read_bounded_from_file(&file, path, max_bytes, metadata.len())
}

fn read_bounded_from_file(
    file: &File,
    path: &Path,
    max_bytes: u64,
    hint_len: u64,
) -> Result<Vec<u8>, FsSafetyError> {
    let capacity = usize::try_from(hint_len.min(max_bytes).min(1024 * 1024)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| FsSafetyError::io(format!("read {}", path.display()), error))?;
    if bytes.len() as u64 > max_bytes {
        return Err(FsSafetyError::SizeLimitExceeded {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    Ok(bytes)
}

/// Create an unnamed temporary file inside `dir` using Linux `O_TMPFILE`.
#[cfg(target_os = "linux")]
pub fn create_anonymous_file(dir: &File, mode: u32) -> Result<File, FsSafetyError> {
    let fd = rfs::openat(
        dir,
        ".",
        OFlags::WRONLY | OFlags::TMPFILE | OFlags::CLOEXEC,
        Mode::from_raw_mode(mode),
    )
    .map_err(|errno| {
        FsSafetyError::io(
            "create anonymous O_TMPFILE artifact",
            io::Error::from(errno),
        )
    })?;
    Ok(File::from(fd))
}

/// Link an unnamed `O_TMPFILE` descriptor into `dir` under `name` without clobbering.
#[cfg(target_os = "linux")]
pub fn link_anonymous_file(dir: &File, file: &File, name: &OsStr) -> Result<(), FsSafetyError> {
    use std::os::fd::AsRawFd;
    validate_single_component(name)?;
    let source = format!("/proc/self/fd/{}", file.as_raw_fd());
    match rfs::linkat(CWD, source, dir, name, AtFlags::SYMLINK_FOLLOW) {
        Ok(()) => Ok(()),
        Err(errno) if errno == rustix::io::Errno::EXIST => {
            Err(FsSafetyError::AlreadyExists(PathBuf::from(name)))
        }
        Err(errno) => Err(FsSafetyError::io(
            format!("link anonymous artifact {}", Path::new(name).display()),
            io::Error::from(errno),
        )),
    }
}

/// Advise the kernel to drop clean page-cache pages for `file` (`posix_fadvise(DONTNEED)`).
///
/// Passing `len == 0` advises eviction through the end of the file. No-op on non-Linux.
pub fn evict_clean_page_cache(file: &File, len: u64) -> Result<(), FsSafetyError> {
    #[cfg(target_os = "linux")]
    {
        let length = std::num::NonZeroU64::new(len);
        rfs::fadvise(file, 0, length, rfs::Advice::DontNeed).map_err(|errno| {
            FsSafetyError::io(
                "release clean page cache via fadvise",
                io::Error::from(errno),
            )
        })?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    #[test]
    fn fifo_is_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("hang.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let started = Instant::now();
        let err = read_bound_regular(&fifo, 1024).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "FIFO open blocked for {:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, FsSafetyError::NotRegularFile(_)),
            "expected NotRegularFile, got {err:?}"
        );

        let canonical_dir = fs::canonicalize(dir.path()).unwrap();
        let bound_dir = open_bound_dir(&canonical_dir).unwrap();
        let started = Instant::now();
        let err = open_regular_at(&bound_dir, OsStr::new("hang.fifo")).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            matches!(err, FsSafetyError::NotRegularFile(_)),
            "expected NotRegularFile from open_regular_at, got {err:?}"
        );
    }

    #[test]
    fn symlink_is_rejected_on_read_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs::write(&real, b"secret").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&real, &link).unwrap();

        let err = read_bound_regular(&link, 1024).unwrap_err();
        assert!(
            matches!(err, FsSafetyError::SymlinkRejected(_)),
            "expected SymlinkRejected on read, got {err:?}"
        );

        let err = write_atomic_replace(&link, b"overwrite", WritePolicy::default()).unwrap_err();
        assert!(
            matches!(err, FsSafetyError::SymlinkRejected(_)),
            "expected SymlinkRejected on write_atomic_replace, got {err:?}"
        );
        assert_eq!(fs::read(&real).unwrap(), b"secret");

        let canonical_dir = fs::canonicalize(dir.path()).unwrap();
        let bound_dir = open_bound_dir(&canonical_dir).unwrap();
        let err = open_regular_at(&bound_dir, OsStr::new("link.txt")).unwrap_err();
        assert!(matches!(err, FsSafetyError::SymlinkRejected(_)));
    }

    #[test]
    fn noclobber_and_rename_noreplace_return_already_exists() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("immutable.json");
        write_atomic_noclobber(&target, b"first", WritePolicy::default()).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);

        let err = write_atomic_noclobber(&target, b"second", WritePolicy::default()).unwrap_err();
        assert!(err.is_already_exists());
        assert!(matches!(err, FsSafetyError::AlreadyExists(_)));
        assert_eq!(fs::read(&target).unwrap(), b"first");

        let source = dir.path().join("staged.json");
        fs::write(&source, b"staged").unwrap();
        let err = rename_noreplace(&source, &target, true).unwrap_err();
        assert!(err.is_already_exists());
        assert!(source.exists(), "source must remain intact on EEXIST");
        assert_eq!(fs::read(&target).unwrap(), b"first");
    }

    #[test]
    fn bounded_read_rejects_above_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        fs::write(&path, vec![b'a'; 128]).unwrap();

        assert_eq!(read_bound_regular(&path, 128).unwrap().len(), 128);
        let err = read_bound_regular(&path, 127).unwrap_err();
        assert!(matches!(
            err,
            FsSafetyError::SizeLimitExceeded { max_bytes: 127, .. }
        ));
    }

    #[test]
    fn temp_file_is_cleaned_up_on_failure_and_never_wedges() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");
        let existing_dir = dir.path().join("dir-target");
        fs::create_dir(&existing_dir).unwrap();

        // Failing replace into a directory must clean up its unique temp file.
        assert!(write_atomic_replace(&existing_dir, b"data", WritePolicy::default()).is_err());
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsStr::new("dir-target")]);

        // Failing bounded JSON write must clean up its temp file and allow immediate retry.
        let large = serde_json::json!({"payload": "x".repeat(512)});
        assert!(
            write_json_pretty_atomic_bounded(&target, &large, 32, WritePolicy::default()).is_err()
        );
        assert!(!target.exists());
        let remaining: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(remaining.is_empty(), "temp files leaked: {remaining:?}");

        // Immediate subsequent write succeeds (no fixed `.tmp` wedge).
        write_json_atomic(
            &target,
            &serde_json::json!({"ok": true}),
            WritePolicy::default(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"ok\":true}\n");
    }

    #[test]
    fn sha256_file_matches_sha256_bytes_across_chunk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi-chunk.bin");
        let payload: Vec<u8> = (0..(SHA256_BUFFER_BYTES * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&path, &payload).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), sha256_bytes(&payload));
    }

    #[test]
    fn process_helpers_report_valid_ids_and_rusage() {
        let _uid = geteuid();
        let _gid = getegid();
        let usage = getrusage(ResourceUsageScope::SelfProcess).expect("getrusage succeeds on unix");
        assert!(usage.total_cpu_micros() >= 0);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(usage.max_rss_bytes.is_some_and(|rss| rss > 0));
    }
}
