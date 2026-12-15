//! One writer per state path. A full snapshot supersedes the previous pending
//! snapshot. The worker never holds the mailbox lock across filesystem I/O.
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::state::StrategyBV2PersistedState as State;
use crate::GbdtWickError;

struct Store {
    path: PathBuf,
    pending: PathBuf,
    _lease: File,
    attempted: u64,
}

fn io_error(err: impl std::fmt::Display) -> GbdtWickError {
    GbdtWickError::StateIo(err.to_string())
}

impl Store {
    fn open(path: &Path) -> Result<Self, GbdtWickError> {
        let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
            GbdtWickError::StateIo(format!("invalid checkpoint path {}", path.display()))
        })?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent).map_err(io_error)?;
        let lease = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(parent.join(format!(".{name}.lock")))
            .map_err(io_error)?;
        lease
            .try_lock()
            .map_err(|err| io_error(format!("cannot lock {}: {err}", path.display())))?;
        let store = Self {
            path: parent.join(name),
            pending: parent.join(format!(".{name}.pending")),
            _lease: lease,
            attempted: 0,
        };
        // A crash after staging but before publication must not reload an older
        // risk state. Validate the staged bytes before replacing the checkpoint.
        if State::load_from_path(&store.pending)?.is_some() {
            store.publish()?;
            store.sync_parent()?;
        }
        Ok(store)
    }

    fn publish(&self) -> Result<(), GbdtWickError> {
        fs::rename(&self.pending, &self.path).map_err(io_error)
    }

    fn sync_parent(&self) -> Result<(), GbdtWickError> {
        #[cfg(unix)]
        File::open(self.path.parent().expect("normalized state parent"))
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)?;
        Ok(())
    }

    fn write(&self, state: &State) -> Result<(), GbdtWickError> {
        state.save_atomic(&self.pending)?;
        self.publish()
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
            return;
        }
        store.attempted = job.version;
        let recovering = self.failed.load(Ordering::Acquire);
        let result = store.write(&job.state).and_then(|()| {
            if recovering {
                store.sync_parent()?;
            }
            Ok(())
        });
        job.published = result.is_ok();
        self.failed.store(!job.published, Ordering::Release);
        if let Err(error) = result {
            if !recovering {
                tracing::error!(path=%store.path.display(), %error, "GBDT checkpoint failed; blocking entry bids");
            }
        }
    }

    fn sync_parent(&self, job: &mut Job) {
        let store = self.store.lock().unwrap();
        if job.version == store.attempted {
            if let Err(error) = store.sync_parent() {
                self.failed.store(true, Ordering::Release);
                job.published = false;
                tracing::error!(path=%store.path.display(), %error, "GBDT directory sync failed; blocking entry bids");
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
            if job.published {
                // Coalesce supplemental directory barriers during a burst.
                slot = self
                    .changed
                    .wait_timeout_while(slot, Duration::from_millis(25), |s| {
                        !s.shutdown && s.pending.is_none()
                    })
                    .unwrap()
                    .0;
                if slot.pending.is_none() {
                    drop(slot);
                    self.sync_parent(&mut job);
                    slot = self.slot.lock().unwrap();
                }
            }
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
        let store = Store::open(path)?;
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
        self.mailbox.slot.lock().unwrap().pending = Some(job);
        self.mailbox.changed.notify_one();
    }
}

impl Drop for CheckpointWriter {
    fn drop(&mut self) {
        self.mailbox.slot.lock().unwrap().shutdown = true;
        self.mailbox.changed.notify_one();
        if self.worker.take().unwrap().join().is_err() {
            tracing::error!("GBDT checkpoint worker panicked");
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
    fn checkpoint_restart_recovers_staged_halt_and_rejects_corrupt_stage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let pending = dir.path().join(".state.pending");
        let mut state = snapshot();
        state.save_atomic(&path).unwrap();
        state.daily_kill_halted = true;
        state.save_atomic(&pending).unwrap();
        let (writer, loaded) = CheckpointWriter::open(&path).unwrap();
        assert_eq!(loaded.unwrap(), state);
        assert!(!pending.exists());
        drop(writer);
        fs::write(&pending, b"corrupt").unwrap();
        assert!(CheckpointWriter::open(&path).is_err());
        assert_eq!(State::load_from_path(&path).unwrap().unwrap(), state);
    }
}
