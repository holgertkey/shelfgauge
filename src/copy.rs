//! A copy of the library (V3 concept section 3.8, Phase 53.4): one `.zip` of the
//! library's `.shelfgauge/` folder without the caches that rebuild themselves.
//!
//! Made by `shelfgauge copy` and **Make a copy of the library** in Settings → Server.
//! The SQLite databases go in through `VACUUM INTO`, so each is whole while the library
//! runs; every other file is copied as it is. Entries keep the `.shelfgauge/` prefix:
//! restoring is unpacking the archive into the folder with the books. The copy holds
//! the library's hub token and keys: whoever has it is the library. It is not
//! encrypted.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::library::{DATA_DIR_NAME, Library};

/// The folders of `.shelfgauge/` left out: caches that rebuild themselves.
pub const SKIPPED_DIRS: &[&str] = &["content", "covers", "cache", "tmp"];

/// The file extensions of SQLite databases, copied with `VACUUM INTO`.
const DATABASES: &[&str] = &["db", "sqlite"];

/// The file name endings never copied: SQLite's side files (the copied database
/// holds their content) and earlier copies.
const SKIPPED_ENDINGS: &[&str] = &["-wal", "-shm", "-journal", ".zip"];

/// An error making or reading a copy.
#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    /// A file could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// A database could not be copied.
    #[error("cannot copy the database {path}: {source}")]
    Database {
        /// The database.
        path: PathBuf,
        /// The cause.
        source: rusqlite::Error,
    },
    /// The archive could not be written or read.
    #[error("{path}: {source}")]
    Zip {
        /// The archive.
        path: PathBuf,
        /// The cause.
        source: zip::result::ZipError,
    },
    /// The destination exists already.
    #[error("{0} exists already")]
    Exists(PathBuf),
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> CopyError + '_ {
    move |source| CopyError::Io {
        path: path.to_owned(),
        source,
    }
}

fn zip_error(path: &Path) -> impl FnOnce(zip::result::ZipError) -> CopyError + '_ {
    move |source| CopyError::Zip {
        path: path.to_owned(),
        source,
    }
}

/// What a copy holds: its file and every entry with its size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyReport {
    /// The archive.
    pub path: PathBuf,
    /// The entries (paths inside the archive) with their sizes, in the archive's order.
    pub entries: Vec<(String, u64)>,
}

impl CopyReport {
    /// The bytes of all entries, uncompressed.
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|(_, size)| size).sum()
    }
}

/// The file name of a copy of `library` made at `now` (Unix seconds):
/// `shelfgauge-<folder>-<date>.zip`, the folder's name with anything but letters,
/// digits, `-` and `_` turned into `_`.
///
/// # Examples
///
/// ```
/// use shelfgauge::copy::file_name;
///
/// assert_eq!(file_name("My books", 1_795_000_000), "shelfgauge-My_books-2026-11-18.zip");
/// ```
pub fn file_name(folder: &str, now: i64) -> String {
    let folder: String = folder
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let folder = if folder.is_empty() {
        "library".to_owned()
    } else {
        folder
    };
    let date = &crate::hub::operator::time_text(now)[..10];
    format!("shelfgauge-{folder}-{date}.zip")
}

/// Where a copy of `library` made at `now` goes unless told: beside the library's
/// folder (never inside it, where the scanner would find it), with `-2`, `-3`, ...
/// added while a file of that name exists.
pub fn default_destination(library: &Library, now: i64) -> PathBuf {
    let root = library.root();
    let folder = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = root.parent().unwrap_or(root);
    let name = file_name(&folder, now);
    let mut path = dir.join(&name);
    let stem = name.trim_end_matches(".zip");
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.zip"));
        n += 1;
    }
    path
}

/// Whether `name` (a file in `.shelfgauge/`) is a database copied with `VACUUM INTO`.
fn is_database(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| DATABASES.contains(&e))
}

/// The files of `dir` to copy, relative to it with `/` separators, sorted.
fn files(dir: &Path) -> Result<Vec<String>, CopyError> {
    fn walk(base: &Path, dir: &Path, top: bool, out: &mut Vec<String>) -> Result<(), CopyError> {
        for entry in std::fs::read_dir(dir).map_err(io(dir))? {
            let entry = entry.map_err(io(dir))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type().map_err(io(&path))?;
            if kind.is_dir() {
                if top && SKIPPED_DIRS.contains(&name.as_str()) {
                    continue;
                }
                walk(base, &path, false, out)?;
            } else if kind.is_file() && !SKIPPED_ENDINGS.iter().any(|e| name.ends_with(e)) {
                let relative = path.strip_prefix(base).unwrap_or(&path);
                let parts: Vec<_> = relative
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                out.push(parts.join("/"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, true, &mut out)?;
    out.sort();
    Ok(out)
}

/// Copies the database `from` whole into the new file `to` (`VACUUM INTO`, which
/// reads one snapshot while the library writes).
fn copy_database(from: &Path, to: &Path) -> Result<(), CopyError> {
    let database = |source| CopyError::Database {
        path: from.to_owned(),
        source,
    };
    let conn = rusqlite::Connection::open_with_flags(
        from,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(database)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))
        .map_err(database)?;
    conn.execute("VACUUM INTO ?1", [to.to_string_lossy().as_ref()])
        .map_err(database)?;
    Ok(())
}

/// Makes a copy of `library` in the new file `to` (refused if it exists). A file that
/// is half written is removed on an error.
///
/// # Examples
///
/// ```
/// let dir = tempfile::tempdir().unwrap();
/// let library = shelfgauge::library::Library::open(dir.path()).unwrap();
/// std::fs::write(library.config_path(), "# Mine.\n").unwrap();
/// let to = dir.path().join("copy.zip");
/// let report = shelfgauge::copy::make(&library, &to).unwrap();
/// assert!(report.entries.iter().any(|(name, _)| name == ".shelfgauge/config.toml"));
/// ```
pub fn make(library: &Library, to: &Path) -> Result<CopyReport, CopyError> {
    if to.exists() {
        return Err(CopyError::Exists(to.to_owned()));
    }
    let result = write(library, to);
    if result.is_err() {
        let _ = std::fs::remove_file(to);
    }
    result
}

fn write(library: &Library, to: &Path) -> Result<CopyReport, CopyError> {
    let data = library.data_dir();
    let names = files(&data)?;
    let file = std::fs::File::create_new(to).map_err(io(to))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    // The databases' snapshots wait in a folder of their own beside the archive.
    let scratch = tempfile::Builder::new()
        .prefix(".shelfgauge-copy-")
        .tempdir_in(
            to.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )
        .map_err(io(to))?;
    let mut entries = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let source = data.join(name);
        let path = if is_database(name) {
            let snapshot = scratch.path().join(format!("{i}.sqlite"));
            copy_database(&source, &snapshot)?;
            snapshot
        } else {
            source
        };
        let entry = format!("{DATA_DIR_NAME}/{name}");
        zip.start_file(entry.as_str(), options)
            .map_err(zip_error(to))?;
        let mut input = std::fs::File::open(&path).map_err(io(&path))?;
        let size = std::io::copy(&mut input, &mut zip).map_err(io(&path))?;
        entries.push((entry, size));
    }
    let mut out = zip.finish().map_err(zip_error(to))?;
    out.flush().map_err(io(to))?;
    out.get_ref().sync_all().map_err(io(to))?;
    Ok(CopyReport {
        path: to.to_owned(),
        entries,
    })
}

/// What the copy `file` holds, read back from it (every entry read through, so a
/// damaged archive is an error).
pub fn check(file: &Path) -> Result<CopyReport, CopyError> {
    let input = std::fs::File::open(file).map_err(io(file))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(input)).map_err(zip_error(file))?;
    let mut entries = Vec::with_capacity(zip.len());
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(zip_error(file))?;
        let name = entry.name().map_err(zip_error(file))?.into_owned();
        let mut size = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = entry.read(&mut buf).map_err(io(file))?;
            if n == 0 {
                break;
            }
            size += n as u64;
        }
        entries.push((name, size));
    }
    Ok(CopyReport {
        path: file.to_owned(),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_holds_the_data_and_whole_databases_without_caches() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let data = library.data_dir();
        std::fs::create_dir_all(data.join("covers")).unwrap();
        std::fs::write(data.join("covers/1.jpg"), b"jpeg").unwrap();
        std::fs::create_dir_all(data.join("annotations/profiles/ann")).unwrap();
        std::fs::write(data.join("annotations/profiles/ann/book.md"), b"# Book").unwrap();
        std::fs::write(data.join("config.toml"), b"# Mine.\n").unwrap();
        // A database in WAL mode with a row only in its WAL: the copy has it.
        let conn = rusqlite::Connection::open(data.join("userdata.sqlite")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE t (x); INSERT INTO t VALUES (42);",
        )
        .unwrap();
        let to = dir.path().join("copy.zip");
        let made = make(&library, &to).unwrap();
        let names: Vec<_> = made.entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                ".shelfgauge/annotations/profiles/ann/book.md",
                ".shelfgauge/config.toml",
                ".shelfgauge/userdata.sqlite"
            ]
        );
        assert_eq!(check(&to).unwrap().entries, made.entries);
        // Refused over an existing file, which stays.
        assert!(matches!(make(&library, &to), Err(CopyError::Exists(_))));
        assert!(to.exists());

        // Unpacked, the database is whole.
        let out = tempfile::tempdir().unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&to).unwrap()).unwrap();
        zip.extract(out.path()).unwrap();
        let copied =
            rusqlite::Connection::open(out.path().join(".shelfgauge/userdata.sqlite")).unwrap();
        let x: i64 = copied
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(x, 42);
        drop(conn);
        // No snapshot is left behind.
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".shelfgauge-copy-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn the_default_destination_is_beside_the_library_and_new() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("books");
        std::fs::create_dir(&root).unwrap();
        let library = Library::open(&root).unwrap();
        let first = default_destination(&library, 1_795_000_000);
        assert_eq!(first, dir.path().join("shelfgauge-books-2026-11-18.zip"));
        std::fs::write(&first, b"").unwrap();
        assert_eq!(
            default_destination(&library, 1_795_000_000),
            dir.path().join("shelfgauge-books-2026-11-18-2.zip")
        );
    }
}
