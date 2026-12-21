//! What the server the hub runs on carries (Phase A): the process's open-files limit,
//! raised at start from the soft to the hard one, and the check of it against
//! `[limits] max_held_calls`; the resources found at start and at `hub reload`
//! ([`Machine`]) and the values of the machine limits set to `"auto"`
//! ([`Machine::resolve`], decision 9). Each formula takes the smallest of its bounds
//! (strict first); an explicit number in `hub.toml` always wins.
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

/// The share of the memory for SQLite's page caches of all the hub's connections
/// (decision 10): an eighth, beside the held calls' quarter and the system's page
/// cache, which holds the mapped database.
pub const DB_CACHE_MEMORY_DIVISOR: u64 = 8;

/// The smallest page cache of a connection: SQLite's own default (2 MiB).
pub const DB_CACHE_MIN: u64 = 2 << 20;

/// The largest page cache of a connection (256 MiB): more brings little to a hub
/// whose database is a few GB, read mostly through the mapped pages.
pub const DB_CACHE_MAX: u64 = 256 << 20;

/// The share of the memory a connection may map of the database: a quarter.
pub const DB_MMAP_MEMORY_DIVISOR: u64 = 4;

/// The most a connection maps (1 GiB); the database beyond it is read as before.
pub const DB_MMAP_MAX: u64 = 1 << 30;

/// The page cache of each of `connections` connections out of `total` bytes, within
/// [`DB_CACHE_MIN`] and [`DB_CACHE_MAX`] (SQLite's default where nothing is known).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::machine::{cache_per_connection, DB_CACHE_MIN};
///
/// assert_eq!(cache_per_connection(0, 5), DB_CACHE_MIN);
/// assert_eq!(cache_per_connection(500 << 20, 5), 100 << 20);
/// ```
pub fn cache_per_connection(total: u64, connections: u32) -> u64 {
    (total / u64::from(connections.max(1))).clamp(DB_CACHE_MIN, DB_CACHE_MAX)
}

/// Bytes of memory one open held call costs (the load test of 2026-12-10:
/// about 64 KB per call, the connection's buffers and the waiting task).
pub const HELD_CALL_MEMORY: u64 = 64 * 1024;

/// Held calls one CPU carries in the background (the load test of 2026-12-10: about
/// 0.07 ms of CPU a second per held call, so 5 000 take a third of a core).
pub const HELD_CALLS_PER_CPU: u64 = 5_000;

/// The share of the memory held calls may take: a quarter.
pub const HELD_CALLS_MEMORY_DIVISOR: u64 = 4;

/// The share of the data directory's disk (free plus what the hub stores) the hub
/// fills at most with `max_total_bytes = "auto"`, in percent; the rest is for the
/// database's own growth, the WAL, the log and the system.
pub const DISK_PERCENT: u64 = 70;

/// The fewest held calls `auto` gives, however small the machine.
pub const MIN_AUTO_HELD: u64 = 64;

/// The resources of the server, as found at start and at `hub reload` (never
/// continuously): what [`Machine::resolve`] turns into the `auto` limits. `None`
/// where the platform does not tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Machine {
    /// The CPUs this process may use.
    pub cpus: u32,
    /// The memory in bytes: the system's, or a container's (cgroup v2 `memory.max`)
    /// when smaller.
    pub memory: Option<u64>,
    /// The free bytes on the data directory's file system (for unprivileged users).
    pub disk_free: Option<u64>,
    /// The open-files limit in force (soft).
    pub open_files: Option<u64>,
}

/// The values of the machine limits for `"auto"` on a [`Machine`], with the words
/// that say where they come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// `[limits] max_held_calls`.
    pub max_held_calls: u32,
    /// `[limits] max_total_bytes` (0: no limit, where the disk is not known).
    pub max_total_bytes: u64,
    /// `[server] db_readers`.
    pub db_readers: u32,
    /// The SQLite page cache of all the hub's connections together, in bytes (shared
    /// out by [`cache_per_connection`]; decision 10).
    pub db_cache_bytes: u64,
    /// SQLite's `mmap_size` per connection, in bytes (0: none). The mapped pages are
    /// the system's page cache, shared by all the connections.
    pub db_mmap_bytes: u64,
    /// What they were derived from: `2 CPUs, 3.8 GiB, 65536 files, 42.0 GiB free`.
    pub source: String,
}

impl Default for Resolved {
    /// Today's defaults, where nothing is known (before [`Machine::resolve`]).
    fn default() -> Self {
        Self {
            max_held_calls: super::held::MAX_HELD as u32,
            max_total_bytes: 0,
            db_readers: 4,
            db_cache_bytes: 0,
            db_mmap_bytes: 0,
            source: "nothing known".to_owned(),
        }
    }
}

impl Machine {
    /// The resources of this machine; `data` is the hub's data directory (its file
    /// system's free space).
    pub fn detect(data: &std::path::Path) -> Self {
        Self {
            cpus: cpus(),
            memory: memory(),
            disk_free: disk_free(data),
            open_files: open_files().map(|files| files.soft),
        }
    }

    /// The `auto` values on this machine, for a hub that stores `stored` bytes now
    /// (they count as free: the hub may keep them).
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub::machine::Machine;
    ///
    /// // The public hub's VPS: 2 vCPU, 3.8 GiB, LimitNOFILE=65536, 44 GB free.
    /// let vps = Machine {
    ///     cpus: 2,
    ///     memory: Some(3_900_000_000),
    ///     disk_free: Some(44_000_000_000),
    ///     open_files: Some(65_536),
    /// };
    /// let auto = vps.resolve(0);
    /// assert_eq!(auto.max_held_calls, 10_000);
    /// assert_eq!(auto.db_readers, 4);
    /// assert_eq!(auto.max_total_bytes, 30_800_000_000);
    /// ```
    pub fn resolve(&self, stored: u64) -> Resolved {
        let mut bounds = Vec::new();
        if let Some(files) = self.open_files {
            bounds.push((files / 2).saturating_sub(OPEN_FILES_RESERVE));
        }
        if let Some(memory) = self.memory {
            bounds.push(memory / HELD_CALLS_MEMORY_DIVISOR / HELD_CALL_MEMORY);
        }
        // Without the open files nor the memory: today's default, not a guess from
        // the CPUs alone.
        let max_held_calls = if bounds.is_empty() {
            super::held::MAX_HELD as u64
        } else {
            bounds.push(u64::from(self.cpus) * HELD_CALLS_PER_CPU);
            bounds.into_iter().min().unwrap_or(0).max(MIN_AUTO_HELD)
        };
        let max_total_bytes = self.disk_free.map_or(0, |free| {
            (u128::from(free.saturating_add(stored)) * u128::from(DISK_PERCENT) / 100) as u64
        });
        Resolved {
            max_held_calls: max_held_calls.min(u64::from(u32::MAX)) as u32,
            max_total_bytes,
            db_readers: auto_db_readers(self.cpus),
            db_cache_bytes: self.memory.map_or(0, |m| m / DB_CACHE_MEMORY_DIVISOR),
            db_mmap_bytes: self
                .memory
                .map_or(0, |m| (m / DB_MMAP_MEMORY_DIVISOR).min(DB_MMAP_MAX)),
            source: self.to_string(),
        }
    }
}

impl std::fmt::Display for Machine {
    /// `2 CPUs, 3.8 GiB, 65536 files, 42.0 GiB free`; what is not known is left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        write!(
            f,
            "{} CPU{}",
            self.cpus,
            if self.cpus == 1 { "" } else { "s" }
        )?;
        if let Some(memory) = self.memory {
            write!(f, ", {:.1} GiB", gib(memory))?;
        }
        if let Some(files) = self.open_files {
            write!(f, ", {files} files")?;
        }
        if let Some(free) = self.disk_free {
            write!(f, ", {:.1} GiB free", gib(free))?;
        }
        Ok(())
    }
}

/// The memory of this machine in bytes, a container's when smaller; `None` off Linux.
fn memory() -> Option<u64> {
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| parse_meminfo(&text))?;
    let cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| cgroup_memory_max(&text, |path| std::fs::read_to_string(path).ok()));
    Some(cgroup.map_or(total, |cap| cap.min(total)))
}

/// `MemTotal` of a `/proc/meminfo` text, in bytes.
fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// The smallest cgroup v2 `memory.max` of this process's cgroup and its parents (a
/// limit set higher up holds below it too); `None` without cgroup v2 or a limit.
/// `read` reads a file (`/sys/fs/cgroup/...`).
fn cgroup_memory_max(cgroup: &str, read: impl Fn(&str) -> Option<String>) -> Option<u64> {
    // cgroup v2: the one line `0::/path`.
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    // Text, not a `PathBuf`: these are Linux paths, with `/` wherever the tests run.
    let mut dir = String::from("/sys/fs/cgroup");
    let mut least: Option<u64> = None;
    let mut check = |dir: &str| {
        let value = read(&format!("{dir}/memory.max"))?;
        let value: u64 = value.trim().parse().ok()?;
        least = Some(least.map_or(value, |least| least.min(value)));
        Some(())
    };
    for part in path.split('/').filter(|part| !part.is_empty()) {
        dir.push('/');
        dir.push_str(part);
        check(&dir);
    }
    least
}

/// The free bytes (for unprivileged users) on the file system of `path`.
fn disk_free(path: &std::path::Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(path).ok()?;
        Some(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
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

    /// The formulas of decision 9 on given machines.
    #[test]
    fn auto_limits_take_the_smallest_bound() {
        let gib = 1u64 << 30;
        let vps = Machine {
            cpus: 2,
            memory: Some(4 * gib),
            disk_free: Some(44 * gib),
            open_files: Some(65_536),
        };
        let auto = vps.resolve(6 * gib);
        // min(32 512 files, 16 384 by memory, 10 000 by CPUs)
        assert_eq!(auto.max_held_calls, 10_000);
        assert_eq!(auto.db_readers, 4);
        assert_eq!(
            auto.max_total_bytes,
            50 * gib * 70 / 100,
            "free plus stored"
        );
        assert_eq!(auto.source, "2 CPUs, 4.0 GiB, 65536 files, 44.0 GiB free");
        // A large server: the open files bound it.
        let large = Machine {
            cpus: 32,
            memory: Some(256 * gib),
            disk_free: Some(4000 * gib),
            open_files: Some(65_536),
        };
        assert_eq!(large.resolve(0).max_held_calls, 32_512);
        assert_eq!(large.resolve(0).db_readers, 16);
        // A container whose memory is a quarter gigabyte: the memory bounds it.
        let small = Machine {
            memory: Some(gib / 4),
            ..vps
        };
        assert_eq!(small.resolve(0).max_held_calls, 1024);
        // The open-files limit of 1024 of a unit without LimitNOFILE.
        let unraised = Machine {
            open_files: Some(1024),
            ..vps
        };
        assert_eq!(unraised.resolve(0).max_held_calls, 256);
        assert_eq!(
            Machine {
                open_files: Some(100),
                ..vps
            }
            .resolve(0)
            .max_held_calls,
            MIN_AUTO_HELD as u32
        );
        // Nothing known but the CPUs (Windows): today's defaults.
        let windows = Machine {
            cpus: 8,
            memory: None,
            disk_free: None,
            open_files: None,
        };
        let auto = windows.resolve(10);
        assert_eq!(auto.max_held_calls, 4096);
        assert_eq!(auto.max_total_bytes, 0);
        assert_eq!(auto.source, "8 CPUs");
        assert_eq!(auto_db_readers(1), 2);
    }

    #[test]
    fn memory_is_read_from_meminfo_and_the_cgroup() {
        let meminfo = "MemTotal:       15779028 kB\nMemFree:  1 kB\n";
        assert_eq!(parse_meminfo(meminfo), Some(15_779_028 * 1024));
        assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
        let files = |limits: &'static [(&'static str, &'static str)]| {
            move |path: &str| {
                (limits.iter())
                    .find(|(p, _)| *p == path)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let cgroup = "0::/system.slice/hub.service\n";
        // The unit's limit, below its slice's.
        let read = files(&[
            ("/sys/fs/cgroup/system.slice/memory.max", "4294967296\n"),
            (
                "/sys/fs/cgroup/system.slice/hub.service/memory.max",
                "1073741824\n",
            ),
        ]);
        assert_eq!(cgroup_memory_max(cgroup, read), Some(1 << 30));
        // A slice's limit holds below it; `max` is no limit.
        let read = files(&[
            ("/sys/fs/cgroup/system.slice/memory.max", "536870912\n"),
            (
                "/sys/fs/cgroup/system.slice/hub.service/memory.max",
                "max\n",
            ),
        ]);
        assert_eq!(cgroup_memory_max(cgroup, read), Some(1 << 29));
        let read = files(&[(
            "/sys/fs/cgroup/system.slice/hub.service/memory.max",
            "max\n",
        )]);
        assert_eq!(cgroup_memory_max(cgroup, read), None);
        // cgroup v1 (no `0::` line), or none.
        assert_eq!(cgroup_memory_max("4:memory:/x\n", files(&[])), None);
        assert_eq!(cgroup_memory_max("", files(&[])), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_machine_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let machine = Machine::detect(dir.path());
        assert!(machine.cpus >= 1);
        assert!(machine.memory.is_some_and(|m| m > 0));
        assert!(machine.disk_free.is_some());
        assert!(machine.open_files.is_some());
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
