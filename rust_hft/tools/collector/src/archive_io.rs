use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

pub fn write_success_marker(data: &Path, digest: &str) -> anyhow::Result<PathBuf> {
    let success = data.with_file_name(format!(
        "{}._SUCCESS",
        data.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    ));
    hft_fs_safety::write_atomic_replace(
        &success,
        format!("{digest}\n").as_bytes(),
        hft_fs_safety::WritePolicy::default(),
    )
    .map_err(anyhow::Error::new)?;
    Ok(success)
}

pub fn segment_partition(timestamp_ns: u64) -> anyhow::Result<(String, String)> {
    let seconds = i64::try_from(timestamp_ns / 1_000_000_000)?;
    let value = chrono::DateTime::from_timestamp(seconds, 0)
        .ok_or_else(|| anyhow::anyhow!("timestamp out of range"))?;
    Ok((
        value.format("%Y-%m-%d").to_string(),
        value.format("%H").to_string(),
    ))
}

pub fn sha256_file(path: &Path) -> anyhow::Result<String> {
    hft_fs_safety::sha256_file(path).map_err(anyhow::Error::new)
}

/// Run a child process with a hard deadline so compression or cloud uploads
/// cannot wedge segment rotation indefinitely.
pub fn command_status_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> anyhow::Result<ExitStatus> {
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            let _ = child.wait();
            anyhow::bail!("child process timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn child_process_timeout_prevents_rotation_wedge() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 5"]);
        let started = Instant::now();
        let error = command_status_with_timeout(&mut command, Duration::from_millis(20))
            .expect_err("sleep must be terminated by the deadline");
        assert!(error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn success_marker_atomic_write_does_not_follow_predictable_temp_symlink() {
        use std::os::unix::fs::symlink;

        let root = tempfile::Builder::new()
            .prefix("monday-marker-test-")
            .tempdir()
            .unwrap();
        let root = root.path();
        let data = root.join("segment.ndjson.zst");
        fs::write(&data, b"compressed").unwrap();
        let victim = root.join("victim");
        fs::write(&victim, b"do-not-touch\n").unwrap();
        symlink(&victim, root.join("segment.ndjson.zst._SUCCESS.tmp")).unwrap();

        let marker = write_success_marker(&data, "abcd").unwrap();
        assert_eq!(fs::read_to_string(marker).unwrap(), "abcd\n");
        assert_eq!(fs::read(&victim).unwrap(), b"do-not-touch\n");
    }

    #[test]
    fn segment_partition_formats_utc_date_and_hour() {
        let ts_ns = 1_700_000_000_u64 * 1_000_000_000;
        let (date, hour) = segment_partition(ts_ns).unwrap();
        assert_eq!(date, "2023-11-14");
        assert_eq!(hour, "22");
    }
}
