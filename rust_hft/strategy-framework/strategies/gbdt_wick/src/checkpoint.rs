//! One writer per state path. A full snapshot supersedes the previous pending
//! snapshot. The worker never holds the mailbox lock across filesystem I/O.
use hft_model_runtime::gbdt::sha256_hex;
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::state::StrategyBV2PersistedState as State;
use crate::GbdtWickError;

struct Store {
    path: PathBuf,
    recovery_path: PathBuf,
    recovery: File,
    lease: File,
    attempted: u64,
}

fn io_error(err: impl std::fmt::Display) -> GbdtWickError {
    GbdtWickError::StateIo(err.to_string())
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

fn private_file(path: &Path, exclusive: bool) -> std::io::Result<File> {
    let mut opts = File::options();
    opts.read(true)
        .write(true)
        .create(true)
        .create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

impl Store {
    fn open(path: &Path, sync: fn(&Path) -> std::io::Result<()>) -> Result<Self, GbdtWickError> {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| io_error(format!("invalid checkpoint path {}", path.display())))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut created = Vec::new();
        for dir in parent
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
        {
            created.push(dir.parent().unwrap_or(Path::new(".")));
        }
        fs::create_dir_all(parent).map_err(io_error)?;
        let lease = private_file(&parent.join(format!(".{name}.lock")), false).map_err(io_error)?;
        lease
            .try_lock()
            .map_err(|err| io_error(format!("cannot lock {}: {err}", path.display())))?;
        if lease.metadata().map_err(io_error)?.len() != 0 {
            return Err(io_error(
                "previous checkpoint failed before recovery was durable",
            ));
        }
        let recovery_path = parent.join(format!(".{name}.recovery"));
        let mut recovery = match private_file(&recovery_path, true) {
            Ok(mut file) => {
                file.write_all(b"empty\n")
                    .and_then(|()| file.sync_all())
                    .map_err(io_error)?;
                file.rewind().map_err(io_error)?;
                file
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                private_file(&recovery_path, false).map_err(io_error)?
            }
            Err(e) => return Err(io_error(e)),
        };
        // Both fixed names must survive a power loss before this writer can
        // acknowledge a single snapshot. Also sync any newly created ancestors.
        sync(parent).map_err(io_error)?;
        for dir in created {
            sync(if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            })
            .map_err(io_error)?;
        }
        let mut record = Vec::new();
        recovery.read_to_end(&mut record).map_err(io_error)?;
        let store = Self {
            path: parent.join(name),
            recovery_path,
            recovery,
            lease,
            attempted: 0,
        };
        if record != b"empty\n" {
            let (digest, bytes) = record
                .split_at_checked(64)
                .ok_or_else(|| io_error("truncated checkpoint recovery"))?;
            if sha256_hex(bytes).as_bytes() != digest {
                return Err(io_error("checkpoint recovery digest mismatch"));
            }
            let state: State = serde_json::from_slice(bytes).map_err(io_error)?;
            state.validate()?;
            store.publish(bytes)?;
        }
        Ok(store)
    }

    fn publish(&self, bytes: &[u8]) -> Result<(), GbdtWickError> {
        State::publish(&self.path, bytes, false)
    }

    fn stage(&mut self, state: &State) -> Result<Vec<u8>, GbdtWickError> {
        let bytes = state.checkpoint_bytes()?;
        self.recovery
            .rewind()
            .and_then(|()| self.recovery.set_len(0))
            .and_then(|()| self.recovery.write_all(sha256_hex(&bytes).as_bytes()))
            .and_then(|()| self.recovery.write_all(&bytes))
            .and_then(|()| self.recovery.sync_all())
            .map_err(io_error)?;
        Ok(bytes)
    }

    fn write(&mut self, state: &State) -> Result<(), GbdtWickError> {
        // Every update carries the complete current risk and rolling state.
        // An old recovery file can never supersede a newer ordinary checkpoint.
        let bytes = match self.stage(state) {
            Ok(bytes) => bytes,
            Err(error) => {
                // Even a failure before truncation must invalidate the previous
                // healthy image. This file was reserved and synced at startup.
                self.lease
                    .set_len(1)
                    .and_then(|()| self.lease.sync_all())
                    .map_err(|err| {
                        io_error(format!(
                            "checkpoint failed ({error}); cannot persist failure marker: {err}"
                        ))
                    })?;
                return Err(error);
            }
        };
        self.publish(&bytes)?;
        if self.lease.metadata().map_err(io_error)?.len() != 0 {
            self.lease
                .set_len(0)
                .and_then(|()| self.lease.sync_all())
                .map_err(io_error)?;
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), GbdtWickError> {
        let parent = self.path.parent().expect("normalized parent");
        if self.recovery.metadata().map_err(io_error)?.len() != b"empty\n".len() as u64 {
            File::open(&self.path)
                .and_then(|file| file.sync_all())
                .map_err(io_error)?;
            sync_directory(parent).map_err(io_error)?;
        }
        fs::remove_file(&self.recovery_path).map_err(io_error)?;
        sync_directory(parent).map_err(io_error)?;
        Ok(())
    }
}

#[derive(Default)]
struct Slot {
    pending: Option<Job>,
    shutdown: bool,
}

struct Job {
    version: u64,
    state: State,
    published: bool,
}

struct Mailbox {
    store: Mutex<Store>,
    slot: Mutex<Slot>,
    changed: Condvar,
    failed: AtomicBool,
}

impl Mailbox {
    // All disk mutations share one version fence. A stale retry must not
    // overwrite a newer safety state, even if the newer attempt failed.
    fn persist(&self, job: &mut Job) {
        let mut store = self.store.lock().unwrap();
        if job.version < store.attempted {
            job.published = true; // superseded, do not reschedule
            return;
        }
        store.attempted = job.version;
        let recovering = self.failed.load(Ordering::Acquire);
        let result = store.write(&job.state);
        job.published = result.is_ok();
        self.failed.store(!job.published, Ordering::Release);
        if let Err(error) = result {
            if !recovering {
                tracing::error!(path=%store.path.display(), %error, "GBDT checkpoint failed; blocking entry bids");
            }
        }
    }

    fn run(&self) {
        let mut slot = self.slot.lock().unwrap();
        loop {
            slot = self
                .changed
                .wait_while(slot, |s| s.pending.is_none() && !s.shutdown)
                .unwrap();
            let Some(mut job) = slot.pending.take() else {
                return;
            };
            let final_attempt = slot.shutdown;
            drop(slot);
            if !job.published {
                self.persist(&mut job);
            }
            slot = self.slot.lock().unwrap();
            if !job.published && slot.pending.is_none() {
                if final_attempt {
                    tracing::error!("GBDT checkpoint still unavailable at shutdown");
                    return;
                }
                let version = job.version;
                slot.pending = Some(job);
                slot = self
                    .changed
                    .wait_timeout_while(slot, Duration::from_millis(100), |s| {
                        !s.shutdown && s.pending.as_ref().is_some_and(|j| j.version == version)
                    })
                    .unwrap()
                    .0;
            }
        }
    }
}

pub(super) struct CheckpointWriter {
    mailbox: Arc<Mailbox>,
    worker: Option<JoinHandle<()>>,
    version: u64,
}

impl CheckpointWriter {
    pub(super) fn open(path: &Path) -> Result<(Self, Option<State>), GbdtWickError> {
        let store = Store::open(path, sync_directory)?;
        let loaded = State::load_from_path(&store.path)?;
        let mailbox = Arc::new(Mailbox {
            store: Mutex::new(store),
            slot: Mutex::new(Slot::default()),
            changed: Condvar::new(),
            failed: AtomicBool::new(false),
        });
        let reader = Arc::clone(&mailbox);
        let worker = thread::Builder::new()
            .name("gbdt-checkpoint".into())
            .spawn(move || reader.run())
            .map_err(io_error)?;
        Ok((
            Self {
                mailbox,
                worker: Some(worker),
                version: 0,
            },
            loaded,
        ))
    }

    pub(super) fn healthy(&self) -> bool {
        !self.mailbox.failed.load(Ordering::Acquire) && !self.worker.as_ref().unwrap().is_finished()
    }

    pub(super) fn submit(&mut self, state: State, durable: bool) {
        self.version += 1;
        let mut job = Job {
            version: self.version,
            state,
            published: false,
        };
        if durable {
            // Synchronous file sync and atomic publication preserve the original
            // risk barrier without blocking on a worker scheduling round trip.
            self.mailbox.persist(&mut job);
        }
        self.mailbox.slot.lock().unwrap().pending = (!job.published).then_some(job);
        self.mailbox.changed.notify_one();
    }
}

impl Drop for CheckpointWriter {
    fn drop(&mut self) {
        self.mailbox.slot.lock().unwrap().shutdown = true;
        self.mailbox.changed.notify_one();
        if self.worker.take().unwrap().join().is_err() {
            tracing::error!("GBDT checkpoint worker panicked");
        } else if !self.mailbox.failed.load(Ordering::Acquire) {
            if let Err(error) = self.mailbox.store.lock().unwrap().finish() {
                tracing::error!(%error, "GBDT checkpoint shutdown sync failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn snapshot() -> State {
        State::initial("d".repeat(64), &[0.3], 0, 1_000.0).unwrap()
    }

    #[test]
    fn checkpoint_exclusive_writer_and_drain_preserve_latest_full_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let (mut writer, loaded) = CheckpointWriter::open(&path).unwrap();
        assert!(loaded.is_none());
        assert!(CheckpointWriter::open(&path).is_err());
        let mut state = snapshot();
        for i in 1..=1000 {
            state.rolling_q50[0] = f64::from(i) / 1000.0;
            writer.submit(state.clone(), false);
        }
        state.cb_blocked_until_ms = 42;
        writer.submit(state.clone(), true);
        assert!(writer.healthy());
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), state);
        state.rolling_q50.push(0.7);
        writer.submit(state.clone(), false);
        drop(writer);
        let (_next, loaded) = CheckpointWriter::open(&path).unwrap();
        assert_eq!(loaded.unwrap(), state);
    }

    #[test]
    fn stale_retry_cannot_overwrite_or_reopen_after_newer_risk_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let (mut writer, _) = CheckpointWriter::open(&path).unwrap();
        let mut stale = Job {
            version: 1,
            state: snapshot(),
            published: false,
        };
        writer.submit(snapshot(), false);
        let mut halted = snapshot();
        halted.emergency_max_dd_halted = true;
        writer.submit(halted.clone(), true);
        writer.mailbox.persist(&mut stale);
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), halted);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        halted.daily_kill_halted = true;
        writer.submit(halted.clone(), true);
        writer.mailbox.persist(&mut stale);
        assert!(!writer.healthy());
        fs::remove_dir(&path).unwrap();
        drop(writer);
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), halted);
    }

    #[test]
    fn checkpoint_retries_a_failed_write_without_another_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let (mut writer, _) = CheckpointWriter::open(&path).unwrap();
        let mut state = snapshot();
        state.emergency_max_dd_halted = true;
        fs::create_dir(&path).unwrap(); // Reject publication after the staging file is durable.
        writer.submit(state.clone(), true);
        assert!(!writer.healthy());
        fs::remove_dir(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !writer.healthy() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(writer.healthy());
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), state);
    }

    #[test]
    fn recovery_survives_publication_failure_and_rejects_torn_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let temp = dir
            .path()
            .join(format!(".state.tmp.{}", std::process::id()));
        let recovery = dir.path().join(".state.recovery");
        let mut state = snapshot();
        state.save_atomic(&path).unwrap();
        let (mut writer, _) = CheckpointWriter::open(&path).unwrap();
        fs::create_dir(&temp).unwrap();
        state.daily_kill_halted = true;
        writer.submit(state.clone(), true);
        assert!(!writer.healthy());
        drop(writer);
        assert!(
            !State::load_from_path(&path)
                .unwrap()
                .unwrap()
                .daily_kill_halted
        );
        fs::remove_dir(&temp).unwrap();
        let (writer, loaded) = CheckpointWriter::open(&path).unwrap();
        assert_eq!(loaded.unwrap(), state);
        drop(writer);
        assert!(!recovery.exists());
        fs::write(&recovery, b"").unwrap();
        assert!(CheckpointWriter::open(&path).is_err());
        fs::write(&recovery, format!("{}{{}}", "a".repeat(64))).unwrap();
        assert!(CheckpointWriter::open(&path).is_err());
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), state);
    }

    #[test]
    fn pre_stage_failure_invalidates_an_older_healthy_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let (mut writer, _) = CheckpointWriter::open(&path).unwrap();
        writer.submit(snapshot(), true);
        let recovery = dir.path().join(".state.recovery");
        writer.mailbox.store.lock().unwrap().recovery = File::open(&recovery).unwrap();
        let mut halted = snapshot();
        halted.emergency_max_dd_halted = true;
        writer.submit(halted, true);
        assert!(!writer.healthy());
        drop(writer);
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), snapshot());
        assert!(CheckpointWriter::open(&path).is_err());
    }

    #[test]
    fn healthy_retry_clears_marker_only_after_full_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut store = Store::open(&path, sync_directory).unwrap();
        let recovery = dir.path().join(".state.recovery");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&store.lease, &store.recovery] {
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        store.write(&snapshot()).unwrap();
        store.recovery = File::open(&recovery).unwrap();
        let mut halted = snapshot();
        halted.daily_kill_halted = true;
        assert!(store.write(&halted).is_err());
        assert_ne!(store.lease.metadata().unwrap().len(), 0);
        store.recovery = private_file(&recovery, false).unwrap();
        store.write(&halted).unwrap();
        assert_eq!(store.lease.metadata().unwrap().len(), 0);
        drop(store);
        let (_writer, loaded) = CheckpointWriter::open(&path).unwrap();
        assert_eq!(loaded.unwrap(), halted);
    }

    #[test]
    fn failed_initial_directory_sync_denies_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        assert!(Store::open(&path, |_| Err(std::io::Error::other(
            "directory sync failed"
        )))
        .is_err());
        let (writer, state) = CheckpointWriter::open(&path).unwrap();
        assert!(state.is_none());
        drop(writer);
    }

    #[test]
    fn restart_restores_acknowledged_risk_and_subsequent_rolling_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut store = Store::open(&path, sync_directory).unwrap();
        let mut state = snapshot();
        state.emergency_max_dd_halted = true;
        store.write(&state).unwrap();
        state.rolling_q50.push(0.7);
        store.write(&state).unwrap();
        drop(store); // Simulate process exit before the shutdown barrier.
        snapshot().save_atomic(&path).unwrap(); // Directory rollback to the old canonical name.
        let (writer, loaded) = CheckpointWriter::open(&path).unwrap();
        assert_eq!(loaded.unwrap(), state);
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), state);
        drop(writer);
    }
}
