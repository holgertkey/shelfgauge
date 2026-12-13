//! The Markdown export: one file per book in `.shelfgauge/annotations/`.
//!
//! Each profile has its own folder, `profiles/<name> (<id>)/` below the export folder
//! (renamed with the profile, kept when it is deleted); see [`Exporter::for_profile`].
//! The first profile's files were once at the root of the export folder (as the
//! owner's, before V3 Phase 53.4); [`Exporter::move_root_files`] moves them once.
//!
//! The files are generated from the database, one way only: edits to them are never
//! read back. A book's file is rewritten atomically (temporary file + rename) after
//! every change to its annotations; its name is
//! `<Authors> — <Title> (<short key>).md`, sanitized for Windows, macOS and Linux. The
//! short key (a hash of the content key) finds the old file when the name changes,
//! and a book without annotations has no file. Every generated file starts with
//! [`MARKER`]; only files with it are ever removed, so files the user put into the
//! folder are left alone.

use std::collections::HashSet;
use std::io::{BufRead, Write as _};
use std::path::{Path, PathBuf};

use shelfgauge_core::annotations::export::{self as form, ExportHead, ExportItem, ExportKind};

use super::Annotation;
use crate::format::model::BlockId;
use crate::profiles::ProfileId;

pub use shelfgauge_core::annotations::export::MARKER;

/// The book a file is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportBook {
    /// The content key.
    pub key: Vec<u8>,
    /// The book id links point to (the last known one).
    pub id: i64,
    /// The title.
    pub title: String,
    /// The authors, joined with `, `.
    pub authors: String,
    /// Whether no book in the library has this content any more (an orphan): the
    /// places of the quotes are not found.
    pub orphan: bool,
}

/// Writes and removes export files.
#[derive(Debug, Clone)]
pub struct Exporter {
    /// The export folder.
    root: PathBuf,
    /// The folder this exporter writes to: `root` or a profile's folder below it.
    dir: PathBuf,
    base_url: String,
}

/// The folder of the profiles' exports, below the export folder.
pub const PROFILES_DIR: &str = "profiles";

impl Exporter {
    /// An exporter into `dir`, linking to the reader at `base_url` (e.g.
    /// `http://127.0.0.1:8742/books`; a trailing slash is ignored).
    pub fn new(dir: impl Into<PathBuf>, base_url: &str) -> Self {
        let dir = dir.into();
        Self {
            root: dir.clone(),
            dir,
            base_url: base_url.trim_end_matches('/').to_owned(),
        }
    }

    /// The folder this exporter writes to.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder of a profile's export: `profiles/<name> (<id>)/` below the export
    /// folder.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::Path;
    /// use shelfgauge::annotations::export::Exporter;
    /// use shelfgauge::profiles::ProfileId;
    ///
    /// let exporter = Exporter::new("/lib/.shelfgauge/annotations", "http://h");
    /// assert_eq!(
    ///     exporter.profile_dir(ProfileId::FIRST, "Me"),
    ///     Path::new("/lib/.shelfgauge/annotations/profiles/Me (1)")
    /// );
    /// assert_eq!(
    ///     exporter.profile_dir(ProfileId(3), "Ann/a"),
    ///     Path::new("/lib/.shelfgauge/annotations/profiles/Ann_a (3)")
    /// );
    /// ```
    pub fn profile_dir(&self, id: ProfileId, name: &str) -> PathBuf {
        let mut name = form::sanitize(name);
        if name.is_empty() {
            name = "Profile".to_owned();
        }
        self.root.join(PROFILES_DIR).join(format!("{name} ({id})"))
    }

    /// The exporter of a profile's files (see [`profile_dir`](Self::profile_dir)).
    pub fn for_profile(&self, id: ProfileId, name: &str) -> Self {
        Self {
            root: self.root.clone(),
            dir: self.profile_dir(id, name),
            base_url: self.base_url.clone(),
        }
    }

    /// Renames a profile's folder after the profile was renamed. If the old folder is
    /// missing or cannot be renamed, the next export writes into the new one (a failure
    /// is logged).
    pub fn rename_profile(&self, id: ProfileId, old_name: &str, new_name: &str) {
        let (old, new) = (
            self.profile_dir(id, old_name),
            self.profile_dir(id, new_name),
        );
        if old == new || !old.is_dir() || new.exists() {
            return;
        }
        if let Err(e) = std::fs::rename(&old, &new) {
            tracing::warn!(profile = %id, error = %e, "cannot rename a profile's export folder");
        }
    }

    /// Moves the generated files at the root of the export folder (the first
    /// profile's, written there before V3 Phase 53.4) into the folder of profile `id`
    /// named `name`; files the user put there stay. Answers how many moved.
    pub fn move_root_files(&self, id: ProfileId, name: &str) -> std::io::Result<usize> {
        let root = Self::new(&self.root, &self.base_url);
        let files: Vec<_> = (root.markdown_files()?.into_iter())
            .filter(|p| is_generated(p))
            .collect();
        if files.is_empty() {
            return Ok(0);
        }
        let dir = self.profile_dir(id, name);
        std::fs::create_dir_all(&dir)?;
        let mut moved = 0;
        for path in files {
            let Some(file) = path.file_name() else {
                continue;
            };
            let to = dir.join(file);
            if to.exists() {
                // Written there since: the root's copy is the older one.
                remove_generated(&path)?;
            } else {
                std::fs::rename(&path, &to)?;
                moved += 1;
            }
        }
        Ok(moved)
    }

    /// Rewrites the file of `book` with its live `annotations` (in book order), or
    /// removes it if there are none. Older files of the same book (other names) are
    /// removed; an unchanged file is not rewritten. Returns the path of the file.
    pub fn write(
        &self,
        book: &ExportBook,
        annotations: &[Annotation],
    ) -> std::io::Result<Option<PathBuf>> {
        let name = file_name(&book.title, &book.authors, &book.key);
        for old in self.files_of(&book.key)? {
            if old.file_name().is_some_and(|n| *n != *name) || annotations.is_empty() {
                remove_generated(&old)?;
            }
        }
        if annotations.is_empty() {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(&name);
        let markdown = render(book, annotations, &self.base_url);
        if std::fs::read(&path).is_ok_and(|old| old == markdown.as_bytes()) {
            return Ok(Some(path));
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(markdown.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&path).map_err(|e| e.error)?;
        Ok(Some(path))
    }

    /// Removes the file(s) of the book with content key `key`.
    pub fn remove(&self, key: &[u8]) -> std::io::Result<()> {
        for path in self.files_of(key)? {
            remove_generated(&path)?;
        }
        Ok(())
    }

    /// Removes generated files that are not in `keep`; returns how many were removed.
    pub fn remove_stale(&self, keep: &HashSet<PathBuf>) -> std::io::Result<usize> {
        let mut removed = 0;
        for path in self.markdown_files()? {
            if !keep.contains(&path) && is_generated(&path) {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Generated files named with the short key of `key`.
    fn files_of(&self, key: &[u8]) -> std::io::Result<Vec<PathBuf>> {
        let tail = format!("({}).md", short_key(key));
        Ok(self
            .markdown_files()?
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&tail))
            })
            .filter(|p| is_generated(p))
            .collect())
    }

    fn markdown_files(&self) -> std::io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_file() && path.extension().is_some_and(|e| e == "md") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }
}

/// Whether the file starts with [`MARKER`].
fn is_generated(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut line = String::new();
    std::io::BufReader::new(file).read_line(&mut line).is_ok() && line.trim_end() == MARKER
}

fn remove_generated(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// 8 hex digits identifying a content key in file names.
pub fn short_key(key: &[u8]) -> String {
    format!("{:08x}", xxhash_rust::xxh3::xxh3_64(key) as u32)
}

/// The export file name of a book: `<Authors> — <Title> (<short key>).md`, safe on
/// every platform.
///
/// # Examples
///
/// ```
/// use shelfgauge::annotations::export::file_name;
///
/// let name = file_name("A/B: C?", "Lev Tolstoy", b"key");
/// assert!(name.starts_with("Lev Tolstoy — A_B_ C_ ("), "{name}");
/// assert!(name.ends_with(").md"));
/// ```
pub fn file_name(title: &str, authors: &str, key: &[u8]) -> String {
    format!(
        "{} ({}).md",
        form::file_stem(title, authors),
        short_key(key)
    )
}

/// The Markdown of a book's annotations: title and authors, the bookmarks, the marks
/// grouped by section, each a quote with its note and a link to the reader, then the
/// notes on places, each with a link to its place. Quotes and notes are plain text
/// paragraphs, not Markdown block quotes.
pub fn render(book: &ExportBook, annotations: &[Annotation], base_url: &str) -> String {
    let link = |block: BlockId, offset: u32| {
        let o = if offset > 0 {
            format!("&o={offset}")
        } else {
            String::new()
        };
        format!(
            "{}/book/{}/read?at={block}&from=mark{o}",
            base_url.trim_end_matches('/'),
            book.id
        )
    };
    // The bookmarks are numbered in the order they were made, as in the reader (a
    // stable sort: the rest keeps book order, and each kind is listed on its own).
    let mut annotations: Vec<&Annotation> = annotations.iter().collect();
    annotations.sort_by_key(|a| if a.is_bookmark() { a.created_at } else { 0 });
    let items: Vec<ExportItem> = annotations
        .into_iter()
        .map(|a| ExportItem {
            kind: if a.place_note {
                ExportKind::PlaceNote
            } else if a.is_bookmark() {
                ExportKind::Bookmark
            } else {
                ExportKind::Quote
            },
            text: &a.quote.text,
            note: a.note.as_deref(),
            section_title: a.section_title.as_deref(),
            label: a.label(),
            href: link(a.anchor.start_block, a.anchor.start_offset),
            lost: a.anchor_lost,
        })
        .collect();
    let head = ExportHead {
        title: book.title.clone(),
        authors: book.authors.clone(),
    };
    form::linked(&head, book.orphan, &items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::tests::sample;

    fn book(title: &str) -> ExportBook {
        ExportBook {
            key: b"key".to_vec(),
            id: 12,
            title: title.into(),
            authors: "A. Author".into(),
            orphan: false,
        }
    }

    #[test]
    fn content_bookmarks_first_then_marks_by_section() {
        let mut quote = sample("First line\nsecond line", Some("My note"));
        quote.anchor.start_block = BlockId::new(40).unwrap();
        let mut other = sample("Elsewhere", None);
        other.section_title = Some("Chapter 2".into());
        other.anchor_lost = true;
        let bookmark = sample("", None);
        let md = render(
            &book("The Book"),
            &[quote, bookmark, other],
            "http://127.0.0.1:8742/",
        );
        assert!(
            md.starts_with(&format!("{MARKER}\n\n# The Book\n\nA. Author\n")),
            "{md}"
        );
        let bookmarks = md.find("## Bookmarks").unwrap();
        let marks = md.find("## Quotes").unwrap();
        assert!(bookmarks < marks, "{md}");
        assert!(
            md.contains(
                "- [Bookmark 1](http://127.0.0.1:8742/book/12/read?at=b3&from=mark) — It was \
                 a dark and stormy night; the rain fell in torrents, except…\n"
            ),
            "{md}"
        );
        assert!(md.contains("### Chapter 1\n\nFirst line\nsecond line\n\nMy note\n\n[open](http://127.0.0.1:8742/book/12/read?at=b40&from=mark)"), "{md}");
        assert!(
            md.contains("### Chapter 2\n\nElsewhere\n\n[place not found]("),
            "{md}"
        );
        assert!(!md.contains("not found:**"), "not an orphan");
        assert!(
            !md.lines().any(|l| l.starts_with('>')),
            "no block quotes: {md}"
        );
        assert!(md.ends_with(")\n"), "{md:?}");

        let mut orphan = book("The Book");
        orphan.orphan = true;
        let md = render(&orphan, &[sample("x", None)], "http://h");
        assert!(md.contains("\n**Place in the book not found:**"), "{md}");
        assert!(
            !md.lines().any(|l| l.starts_with('>')),
            "no block quotes: {md}"
        );
        assert!(!md.contains("## Bookmarks"), "{md}");
    }

    #[test]
    fn bookmarks_are_numbered_in_the_order_they_were_made() {
        let mut early_in_book = sample("", None);
        early_in_book.quote.suffix = "Early".into();
        early_in_book.created_at = 20;
        let mut late_in_book = sample("", None);
        late_in_book.anchor.start_block = BlockId::new(90).unwrap();
        late_in_book.quote.suffix = "Late".into();
        late_in_book.created_at = 10;
        let quote = sample("Quoted", None);
        let md = render(
            &book("B"),
            &[early_in_book, quote, late_in_book],
            "http://h",
        );
        assert!(
            md.contains(
                "- [Bookmark 1](http://h/book/12/read?at=b90&from=mark) — Late\n\
                 - [Bookmark 2](http://h/book/12/read?at=b3&from=mark) — Early\n"
            ),
            "{md}"
        );
    }

    #[test]
    fn notes_on_places_come_last_with_their_place() {
        let mut note = sample("", Some("A thought\non two lines"));
        note.place_note = true;
        let named = sample("", Some("Named bookmark"));
        let quote = sample("Quoted", None);
        let md = render(&book("B"), &[note, named, quote], "http://h");
        let (bookmarks, quotes, notes) = (
            md.find("## Bookmarks").unwrap(),
            md.find("## Quotes").unwrap(),
            md.find("## Notes").unwrap(),
        );
        assert!(bookmarks < quotes && quotes < notes, "{md}");
        assert!(
            md.contains("- [Bookmark 1](http://h/book/12/read?at=b3&from=mark) — Named bookmark\n"),
            "a bookmark with a note: {md}"
        );
        assert!(
            md.ends_with(
                "## Notes\n\nA thought\non two lines\n\n[It was a dark and stormy night; the \
                 rain fell in torrents, except…](http://h/book/12/read?at=b3&from=mark)\n"
            ),
            "{md}"
        );
    }

    #[test]
    fn no_break_spaces_become_plain_spaces() {
        let mut quote = sample("Word\u{a0}— word\nsecond\u{202f}line", Some("a\u{a0}note"));
        quote.section_title = Some("Chapter\u{a0}1".into());
        let mut bookmark = sample("", None);
        bookmark.section_title = Some("Part\u{a0}2".into());
        let md = render(&book("The\u{a0}Book"), &[quote, bookmark], "http://h");
        assert!(!md.contains(['\u{a0}', '\u{202f}']), "{md:?}");
        assert!(
            md.contains("### Chapter 1\n\nWord — word\nsecond line\n\na note\n"),
            "{md}"
        );
        assert!(md.contains("# The Book\n"), "{md}");
    }

    #[test]
    fn file_names_are_safe_everywhere() {
        let name = file_name("  CON  ", "", b"k");
        assert!(name.starts_with("_CON ("), "{name}");
        assert!(file_name("com1.txt", "", b"k").starts_with("_com1.txt ("));
        assert!(file_name("COMMA", "", b"k").starts_with("COMMA ("));
        assert!(file_name("...", "", b"k").starts_with("Untitled ("));
        let name = file_name("a\tb\nc*?<>|\"\\", "x", b"k");
        assert!(name.starts_with("x — a b c_______ ("), "{name}");
        let long = file_name(&"слово ".repeat(100), "", b"k");
        assert!(
            crate::annotations::text::char_len(&long) <= 120 + 16,
            "{long}"
        );
        // The same title and authors with different content: different files.
        assert_ne!(file_name("T", "A", b"k1"), file_name("T", "A", b"k2"));
        assert_eq!(short_key(b"k1").len(), 8);
    }

    #[test]
    fn write_rename_and_remove() {
        let dir = tempfile::tempdir().unwrap();
        let exporter = Exporter::new(dir.path().join("annotations"), "http://h");
        let a = [sample("quote", None)];
        let first = exporter.write(&book("Old title"), &a).unwrap().unwrap();
        assert!(first.is_file());
        assert!(is_generated(&first));
        // A user's own file with a matching name is never touched.
        let mine = exporter
            .dir()
            .join(format!("Mine ({}).md", short_key(b"key")));
        std::fs::write(&mine, "my notes").unwrap();
        // Rewrite in place.
        assert_eq!(
            exporter.write(&book("Old title"), &a).unwrap(),
            Some(first.clone())
        );
        // Renamed book: the old file goes.
        let second = exporter.write(&book("New title"), &a).unwrap().unwrap();
        assert_ne!(first, second);
        assert!(!first.exists() && second.is_file());
        // No annotations left: no file.
        assert_eq!(exporter.write(&book("New title"), &[]).unwrap(), None);
        assert!(!second.exists());
        assert!(mine.exists());

        let kept = exporter.write(&book("Kept"), &a).unwrap().unwrap();
        let mut other = book("Other");
        other.key = b"other".to_vec();
        let stale = exporter.write(&other, &a).unwrap().unwrap();
        let keep: HashSet<PathBuf> = [kept.clone()].into();
        assert_eq!(exporter.remove_stale(&keep).unwrap(), 1);
        assert!(kept.exists() && !stale.exists() && mine.exists());
        exporter.remove(b"key").unwrap();
        assert!(!kept.exists() && mine.exists());
        // No temporary files are left behind.
        let names: Vec<_> = std::fs::read_dir(exporter.dir()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn the_first_profiles_files_move_from_the_root_once() {
        let dir = tempfile::tempdir().unwrap();
        let exporter = Exporter::new(dir.path().join("annotations"), "http://h");
        let a = [sample("quote", None)];
        // As the owner's export was written before.
        let old = exporter.write(&book("T"), &a).unwrap().unwrap();
        let theirs = exporter.dir().join("notes.md");
        std::fs::write(&theirs, "mine").unwrap();
        assert_eq!(exporter.move_root_files(ProfileId::FIRST, "Me").unwrap(), 1);
        let first = exporter.for_profile(ProfileId::FIRST, "Me");
        assert!(!old.exists() && theirs.exists());
        assert!(first.dir().join(old.file_name().unwrap()).is_file());
        assert_eq!(exporter.move_root_files(ProfileId::FIRST, "Me").unwrap(), 0);
    }

    #[test]
    fn profile_folders() {
        let dir = tempfile::tempdir().unwrap();
        let exporter = Exporter::new(dir.path().join("annotations"), "http://h");
        let a = [sample("quote", None)];
        let first = exporter.for_profile(ProfileId::FIRST, "Me");
        assert_eq!(first.dir(), exporter.dir().join("profiles/Me (1)"));
        let anna = exporter.for_profile(ProfileId(2), "Anna");
        let file = anna.write(&book("T"), &a).unwrap().unwrap();
        assert!(file.starts_with(dir.path().join("annotations/profiles/Anna (2)")));
        let mine = first.write(&book("T"), &a).unwrap().unwrap();
        // One profile's stale-file sweep never touches another's folder.
        assert_eq!(first.remove_stale(&HashSet::new()).unwrap(), 1);
        assert!(!mine.exists() && file.exists());
        first.remove(b"key").unwrap();
        assert!(file.exists());

        exporter.rename_profile(ProfileId(2), "Anna", "Ann:a");
        let renamed = exporter.profile_dir(ProfileId(2), "Ann:a");
        assert!(renamed.ends_with("profiles/Ann_a (2)"));
        assert!(renamed.join(file.file_name().unwrap()).is_file());
        assert!(!file.exists());
        // A missing folder is not an error.
        exporter.rename_profile(ProfileId(5), "X", "Y");
        assert_eq!(
            exporter.profile_dir(ProfileId(4), "..."),
            exporter.dir().join("profiles/Profile (4)")
        );
    }
}
