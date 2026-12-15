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
    pending: Option<(u64, State)>,
    attempted: u64,
    shutdown: bool,
}

#[derive(Default)]
struct Mailbox {
    slot: Mutex<Slot>,
    changed: Condvar,
    failed: AtomicBool,
}

impl Mailbox {
    fn run(&self, store: Store) {
        let mut slot = self.slot.lock().unwrap();
        loop {
            slot = self
                .changed
                .wait_while(slot, |s| s.pending.is_none() && !s.shutdown)
                .unwrap();
            let Some((version, state)) = slot.pending.take() else {
                return;
            };
            let final_attempt = slot.shutdown;
            drop(slot);
            let mut result = store.write(&state);
            // Preserve the original acknowledgement point: sync the file and
            // atomically publish the canonical name before returning to strategy.
            // Coalesce additional directory barriers for a burst of snapshots.
            // After any failure, require both barriers before reopening entry.
            let recovering = self.failed.load(Ordering::Acquire);
            if result.is_ok() && recovering {
                result = store.sync_parent();
            }
            slot = self.slot.lock().unwrap();
            slot.attempted = version;
            self.failed.store(result.is_err(), Ordering::Release);
            self.changed.notify_all();
            if result.is_ok() && !recovering {
                slot = self
                    .changed
                    .wait_timeout_while(slot, Duration::from_millis(25), |s| {
                        !s.shutdown && s.pending.is_none()
                    })
                    .unwrap()
                    .0;
                if slot.pending.is_none() {
                    drop(slot);
                    result = store.sync_parent();
                    slot = self.slot.lock().unwrap();
                    if result.is_err() {
                        self.failed.store(true, Ordering::Release);
                    }
                }
            }
            if let Err(error) = result {
                if !recovering || final_attempt {
                    drop(slot);
                    tracing::error!(path=%store.path.display(), %error, final_attempt, "GBDT checkpoint failed; blocking entry bids");
                    slot = self.slot.lock().unwrap();
                }
                if final_attempt {
                    return;
                }
                // Keep the failed snapshot unless a newer full snapshot is waiting.
                if slot.pending.is_none() {
                    slot.pending = Some((version, state));
                    slot = self
                        .changed
                        .wait_timeout_while(slot, Duration::from_millis(100), |s| {
                            !s.shutdown && s.pending.as_ref().is_some_and(|(v, _)| *v == version)
                        })
                        .unwrap()
                        .0;
                }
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
        let mailbox = Arc::new(Mailbox::default());
        let reader = Arc::clone(&mailbox);
        let worker = thread::Builder::new()
            .name("gbdt-checkpoint".into())
            .spawn(move || reader.run(store))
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
        let mut slot = self.mailbox.slot.lock().unwrap();
        slot.pending = Some((self.version, state));
        self.mailbox.changed.notify_one();
        // No other producer can overwrite a synchronous request while we wait.
        // A failed attempt closes entry and remains queued for background retry.
        while durable
            && slot.attempted < self.version
            && !self.worker.as_ref().unwrap().is_finished()
        {
            slot = self
                .mailbox
                .changed
                .wait_timeout(slot, Duration::from_secs(1))
                .unwrap()
                .0;
        }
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
