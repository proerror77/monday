use fs4::FileExt;
use hft_fs_safety::{
    ensure_not_symlink, ensure_real_directory, read_bound_regular,
    write_json_pretty_atomic_bounded, WritePolicy,
};
use rustix::fs::{self as rfs, Mode, OFlags, CWD};
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::{DeepWickError, DwResult};

const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_JSON_WRITE_BYTES: u64 = 16 * 1024 * 1024;

pub struct StateDirLock {
    _file: File,
    pub lock_path: PathBuf,
}

fn open_dir_nofollow(directory: &Path) -> DwResult<File> {
    ensure_not_symlink(directory)
        .map_err(|err| DeepWickError::Storage(format!("unsafe directory: {err}")))?;
    if !directory.exists() {
        std::fs::create_dir_all(directory).map_err(|err| {
            DeepWickError::Storage(format!("create directory {}: {err}", directory.display()))
        })?;
    }
    ensure_real_directory(directory)
        .map_err(|err| DeepWickError::Storage(format!("directory is not real dir: {err}")))?;
    let fd = rfs::openat(
        CWD,
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| {
        DeepWickError::Storage(format!(
            "open directory {} failed: {}",
            directory.display(),
            std::io::Error::from(errno)
        ))
    })?;
    Ok(File::from(fd))
}

pub fn acquire_state_lock(state_dir: &Path) -> DwResult<StateDirLock> {
    let dir = open_dir_nofollow(state_dir)?;
    let lock_name = ".runtime.lock";
    let lock_path = state_dir.join(lock_name);
    let fd = rfs::openat(
        &dir,
        lock_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|errno| {
        DeepWickError::Storage(format!(
            "open lock file {} failed: {}",
            lock_path.display(),
            std::io::Error::from(errno)
        ))
    })?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|err| {
        DeepWickError::Storage(format!("fstat lock file {}: {err}", lock_path.display()))
    })?;
    if !meta.is_file() {
        return Err(DeepWickError::Storage(format!(
            "lock path {} is not a regular file",
            lock_path.display()
        )));
    }
    FileExt::try_lock(&file).map_err(|err| {
        DeepWickError::Runtime(format!(
            "another deep_wick_live process holds {} ({err})",
            lock_path.display()
        ))
    })?;
    Ok(StateDirLock {
        _file: file,
        lock_path,
    })
}

pub fn safe_read_text(path: &Path) -> DwResult<String> {
    let bytes = read_bound_regular(path, MAX_READ_BYTES)
        .map_err(|err| DeepWickError::Storage(format!("read {}: {err}", path.display())))?;
    String::from_utf8(bytes)
        .map_err(|err| DeepWickError::Storage(format!("utf-8 decode {}: {err}", path.display())))
}

pub fn atomic_write_json<T: Serialize>(path: &Path, payload: &T, mode: u32) -> DwResult<()> {
    let parent = path.parent().ok_or_else(|| {
        DeepWickError::Storage(format!("path {} has no parent directory", path.display()))
    })?;
    ensure_not_symlink(parent)
        .map_err(|err| DeepWickError::Storage(format!("parent symlink rejected: {err}")))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|err| {
            DeepWickError::Storage(format!("create parent {}: {err}", parent.display()))
        })?;
    }
    let policy = WritePolicy::default()
        .with_mode(mode)
        .with_sync_parent(true)
        .with_create_parent(false)
        .with_reject_symlink(true);
    write_json_pretty_atomic_bounded(path, payload, MAX_JSON_WRITE_BYTES, policy)
        .map_err(|err| DeepWickError::Storage(format!("atomic write {}: {err}", path.display())))
}

pub fn append_jsonl<T: Serialize>(path: &Path, record: &T) -> DwResult<()> {
    let parent = path.parent().ok_or_else(|| {
        DeepWickError::Storage(format!("path {} has no parent directory", path.display()))
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        DeepWickError::Storage(format!("path {} has no filename", path.display()))
    })?;
    let dir = open_dir_nofollow(parent)?;
    let fd = rfs::openat(
        &dir,
        file_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|errno| {
        DeepWickError::Storage(format!(
            "open jsonl {} failed: {}",
            path.display(),
            std::io::Error::from(errno)
        ))
    })?;
    let mut file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|err| DeepWickError::Storage(format!("fstat jsonl {}: {err}", path.display())))?;
    if !meta.is_file() {
        return Err(DeepWickError::Storage(format!(
            "jsonl path {} is not a regular file",
            path.display()
        )));
    }
    let mut line = serde_json::to_vec(record)
        .map_err(|err| DeepWickError::Storage(format!("serialize jsonl record: {err}")))?;
    line.push(b'\n');
    file.write_all(&line)
        .map_err(|err| DeepWickError::Storage(format!("write jsonl {}: {err}", path.display())))?;
    file.flush()
        .map_err(|err| DeepWickError::Storage(format!("flush jsonl {}: {err}", path.display())))
}

pub fn verify_jsonl_writable(path: &Path) -> DwResult<()> {
    let parent = path.parent().ok_or_else(|| {
        DeepWickError::Storage(format!("jsonl path {} has no parent", path.display()))
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        DeepWickError::Storage(format!("jsonl path {} has no file name", path.display()))
    })?;
    let dir = open_dir_nofollow(parent)?;
    let fd = rfs::openat(
        &dir,
        file_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|errno| {
        DeepWickError::Storage(format!(
            "open jsonl {} failed: {}",
            path.display(),
            std::io::Error::from(errno)
        ))
    })?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|err| DeepWickError::Storage(format!("fstat jsonl {}: {err}", path.display())))?;
    if !meta.is_file() {
        return Err(DeepWickError::Storage(format!(
            "jsonl path {} is not a regular file",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn refuses_symlinks_without_modifying_target() {
        let dir = tempdir().unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, "KEEP_ME").unwrap();
        let link = dir.path().join("state.json");
        symlink(&victim, &link).unwrap();

        assert!(atomic_write_json(&link, &json!({"a": 1}), 0o600).is_err());
        assert!(append_jsonl(&link, &json!({"a": 1})).is_err());
        assert!(safe_read_text(&link).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "KEEP_ME");
    }

    #[test]
    fn state_lock_is_exclusive() {
        let dir = tempdir().unwrap();
        let _lock1 = acquire_state_lock(dir.path()).unwrap();
        assert!(acquire_state_lock(dir.path()).is_err());
    }
}
