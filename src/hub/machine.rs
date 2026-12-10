//! What the server the hub runs on carries (Phase A): the process's open-files limit,
//! raised at start from the soft to the hard one, and the check of it against
//! `[limits] max_held_calls`.
//!
//! Every held call is an open connection from the proxy, so a hub that holds `n`
//! calls needs about `2 × n` file descriptors (the connection and, while a call is
//! answered, the proxy's next one) plus the database, the blob files and the
//! listener. A process starts with the soft limit its parent gave it, often 1 024,
//! whatever the hard limit allows: the hub raises it itself, so an operator who runs
//! it without `deploy/hub/` (no `LimitNOFILE`) cannot trip over it.

/// File descriptors the hub needs beside its held calls: the database and its WAL,
/// the read pool, blob files being read or written, the listener, the log.
pub const OPEN_FILES_RESERVE: u64 = 256;

/// A process's open-files limit (`RLIMIT_NOFILE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFiles {
    /// The limit in force: opening a file past it fails with `EMFILE`.
    pub soft: u64,
    /// The most the process may raise its soft limit to.
    pub hard: u64,
}

/// The open files a hub holding `max_held_calls` calls needs:
/// `2 × max_held_calls + 256` ([`OPEN_FILES_RESERVE`]).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::machine::open_files_needed;
///
/// assert_eq!(open_files_needed(4096), 8448);
/// ```
pub fn open_files_needed(max_held_calls: u32) -> u64 {
    2 * u64::from(max_held_calls) + OPEN_FILES_RESERVE
}

/// A warning when an open-files limit of `limit` is too small for `max_held_calls`
/// held calls ([`open_files_needed`]); `None` when it is enough.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::machine::open_files_warning;
///
/// assert!(open_files_warning(1024, 4096).is_some());
/// assert!(open_files_warning(65536, 4096).is_none());
/// ```
pub fn open_files_warning(limit: u64, max_held_calls: u32) -> Option<String> {
    let needed = open_files_needed(max_held_calls);
    (limit < needed).then(|| {
        format!(
            "the open-files limit is {limit}, below the {needed} that `limits.max_held_calls` \
             ({max_held_calls}) needs: new connections fail with `Too many open files` \
             before the held calls are full (raise the hard limit, `LimitNOFILE=65536` in a \
             systemd unit, or lower `limits.max_held_calls`)"
        )
    })
}

/// This process's open-files limit; `None` where there is none to read (Windows).
pub fn open_files() -> Option<OpenFiles> {
    #[cfg(unix)]
    {
        rlimit::Resource::NOFILE
            .get()
            .ok()
            .map(|(soft, hard)| OpenFiles { soft, hard })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Raises this process's soft open-files limit to the hard one (on macOS to
/// `kern.maxfilesperproc` when that is lower); returns the limit before and after.
/// `None` where there is no such limit (Windows); an error when the limit cannot be
/// read or set.
pub fn raise_open_files() -> Option<std::io::Result<(OpenFiles, OpenFiles)>> {
    #[cfg(unix)]
    {
        let read = || {
            rlimit::Resource::NOFILE
                .get()
                .map(|(soft, hard)| OpenFiles { soft, hard })
        };
        Some((|| {
            let before = read()?;
            rlimit::increase_nofile_limit(u64::MAX)?;
            Ok((before, read()?))
        })())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The CPUs this process may use (a cgroup CPU quota included, on Linux); 1 when
/// unknown.
pub fn cpus() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// `[server] db_readers = "auto"`: twice the CPUs, 2 to 16. More readers than cores
/// help only while a reader waits for the disk.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::machine::auto_db_readers;
///
/// assert_eq!(auto_db_readers(1), 2);
/// assert_eq!(auto_db_readers(2), 4);
/// assert_eq!(auto_db_readers(64), 16);
/// ```
pub fn auto_db_readers(cpus: u32) -> u32 {
    cpus.saturating_mul(2).clamp(2, 16)
}

/// The blob file reads and writes at once: four per CPU, 4 to 64 (each is short and
/// mostly waits for the disk).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::machine::auto_file_tasks;
///
/// assert_eq!(auto_file_tasks(2), 8);
/// assert_eq!(auto_file_tasks(1), 4);
/// assert_eq!(auto_file_tasks(32), 64);
/// ```
pub fn auto_file_tasks(cpus: u32) -> u32 {
    cpus.saturating_mul(4).clamp(4, 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_needed_open_files_cover_two_per_held_call_and_the_reserve() {
        assert_eq!(open_files_needed(0), 256);
        assert_eq!(open_files_needed(4096), 8448);
        assert_eq!(open_files_needed(u32::MAX), 2 * u64::from(u32::MAX) + 256);
        // The limit of production's unit before Phase A, against the default.
        let warning = open_files_warning(1024, 4096).unwrap();
        assert!(
            warning.contains("1024") && warning.contains("8448"),
            "{warning}"
        );
        assert!(open_files_warning(8448, 4096).is_none(), "exactly enough");
        assert!(open_files_warning(8447, 4096).is_some());
        assert!(open_files_warning(65536, 16_000).is_none());
    }

    /// Run in a child process (this test binary again, this test only), so the test
    /// runner's own limit is not changed: the child lowers its soft limit, raises it
    /// and prints both.
    #[cfg(unix)]
    #[test]
    fn raising_sets_the_soft_limit_to_the_hard_one() {
        const CHILD: &str = "SHELFGAUGE_RAISE_OPEN_FILES_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let hard = open_files().unwrap().hard;
            rlimit::Resource::NOFILE.set(64.min(hard), hard).unwrap();
            let (before, after) = raise_open_files().unwrap().unwrap();
            println!("RAISED {} {} {}", before.soft, after.soft, after.hard);
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hub::machine::tests::raising_sets_the_soft_limit_to_the_hard_one",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}");
        let line = stdout
            .lines()
            .find_map(|line| line.split_once("RAISED ").map(|(_, rest)| rest))
            .unwrap_or_else(|| panic!("the child did not report: {stdout}"));
        let numbers: Vec<u64> = line.split(' ').map(|n| n.parse().unwrap()).collect();
        let hard = open_files().unwrap().hard;
        assert_eq!(numbers[0], 64.min(hard), "lowered first");
        assert_eq!(numbers[2], hard, "the hard limit is kept");
        if cfg!(target_os = "macos") {
            // Raised to `kern.maxfilesperproc` when that is below the hard limit.
            assert!(numbers[1] > numbers[0] || numbers[0] == hard);
        } else {
            assert_eq!(numbers[1], hard, "the soft limit is the hard one");
        }
    }
}
