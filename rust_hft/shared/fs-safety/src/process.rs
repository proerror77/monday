//! Safe wrappers for POSIX process identity and resource usage queries.

#[cfg(unix)]
use rustix::process as rustix_process;

/// Scope for [`getrusage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceUsageScope {
    /// Current process (`RUSAGE_SELF`).
    SelfProcess,
    /// Terminated and waited-for child processes (`RUSAGE_CHILDREN`).
    Children,
    /// Current thread (`RUSAGE_THREAD` on Linux; falls back to `RUSAGE_SELF` on macOS/BSD).
    CurrentThread,
}

/// Process or thread CPU and peak resident-memory telemetry from `getrusage(2)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResourceUsage {
    pub user_time_micros: i128,
    pub system_time_micros: i128,
    /// Peak resident set size converted to bytes (accounting for macOS bytes vs Linux KiB).
    pub max_rss_bytes: Option<u64>,
}

impl ResourceUsage {
    /// Sum of user and system CPU time in microseconds.
    pub fn total_cpu_micros(self) -> i128 {
        self.user_time_micros + self.system_time_micros
    }
}

/// Effective user ID of the calling process.
#[cfg(unix)]
pub fn geteuid() -> u32 {
    rustix_process::geteuid().as_raw()
}

/// Effective group ID of the calling process.
#[cfg(unix)]
pub fn getegid() -> u32 {
    rustix_process::getegid().as_raw()
}

/// Read resource usage telemetry via `getrusage(2)` without exposing raw pointers to callers.
///
/// Returns `None` if the OS call fails or the platform does not support `getrusage`.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn getrusage(scope: ResourceUsageScope) -> Option<ResourceUsage> {
    let who = match scope {
        ResourceUsageScope::SelfProcess => libc::RUSAGE_SELF,
        ResourceUsageScope::Children => libc::RUSAGE_CHILDREN,
        ResourceUsageScope::CurrentThread => {
            #[cfg(target_os = "linux")]
            {
                libc::RUSAGE_THREAD
            }
            #[cfg(not(target_os = "linux"))]
            {
                libc::RUSAGE_SELF
            }
        }
    };
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is a valid, aligned, writable `libc::rusage` buffer and `who` is a
    // valid POSIX/Linux `RUSAGE_*` selector for the current process, thread, or children.
    let status = unsafe { libc::getrusage(who, usage.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: `libc::getrusage` returned 0, guaranteeing `usage` is fully initialized.
    let usage = unsafe { usage.assume_init() };
    let timeval_micros =
        |tv: libc::timeval| i128::from(tv.tv_sec) * 1_000_000 + i128::from(tv.tv_usec);
    let max_rss_bytes = u64::try_from(usage.ru_maxrss)
        .ok()
        .and_then(convert_max_rss_bytes);
    Some(ResourceUsage {
        user_time_micros: timeval_micros(usage.ru_utime),
        system_time_micros: timeval_micros(usage.ru_stime),
        max_rss_bytes,
    })
}

#[cfg(unix)]
fn convert_max_rss_bytes(value: u64) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        Some(value)
    }
    #[cfg(target_os = "linux")]
    {
        value.checked_mul(1024)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = value;
        None
    }
}

/// Read resource usage telemetry; returns `None` on non-Unix targets.
#[cfg(not(unix))]
pub fn getrusage(_scope: ResourceUsageScope) -> Option<ResourceUsage> {
    None
}
