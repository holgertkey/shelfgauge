# shelfgauge — Architecture

> Status: v1 implemented (scanner, storage, web server, library and reading mode,
> hardening), annotations (0.6.0), reader settings (0.7.0), EPUB (0.8.0), plain text
> and `.fbz` (0.9.0), HTML (0.10.0, opt-in), search within the book (0.11.0), library
> statistics (0.12.0), the settings page (0.13.0), remote access (0.16.0). The V2 hub
> below is built: the core crate and the publication format (0.17.0), the hub server,
> the instance side and the reader app (0.18.0), `.sgbook` book files (0.19.0), a
> public hub (0.20.0), libraries with accounts and the library key (0.21.0), the
> library's catalog in Explore (0.22.0), the finished mark (0.23.0), books kept on the
> device and the hub as a mailbox (0.24.0), held calls and faster delivery (0.25.0). V3, the network of
> libraries, starts with 0.26.0: addresses `name.library@hub`, the personal key,
> recovery and the account's end, registration and probation, the operator's tools,
> receipts and the contact window; 0.27.0 adds asking a library on the same hub by
> its address: library keys and cards, mailboxes, access to a catalog and the
> audience catalog; 0.28.0 adds mail between people and groups on one hub, sharing books
> with granted readers, trusted libraries, automatic letters, libraries without an owner
> with a copy and a recovery code of their own, the Dashboard and the hub's capacity;
> 0.29.0 adds exchange between hubs: requests, letters, catalogs and shared books of
> libraries of other hubs, and several accounts in one browser
> (the "V3 Phase" notes below; the plan is `.debug/docs/sg-v3devplan.md`). OPDS is deferred (see "Crates", "Publication
> format", "Hub server", "Reader app", "Instance side" and "Book files").

`shelfgauge` is a single-binary Rust app that indexes a directory tree of ebook files (FB2
(also `.fbz`), EPUB, TXT and opt-in HTML, plain files and `.zip` archives with any number of books inside) into a local SQLite DB
and serves a browsable, server-rendered web library on a fixed `localhost` port. License: MIT.
**Documentation:** the README (what it is, a quick start), the User Guide `docs/book/`
(mdBook, published at `https://shelfgauge.org/guide/`), the project's page `site/` at
`https://shelfgauge.org/` (static HTML and CSS, no script, nothing from other hosts; both
assembled by `scripts/build-site.sh` and published on GitHub Pages by
`.github/workflows/pages.yml`; `tests/docs.rs` checks the guide's settings page, the links
and pictures of both, and the page's Content Security Policy), `docs/HUB.md` for hub
operators, and this file.

Key design points to keep in mind when implementing:

- **Everything lives under `.shelfgauge/`** inside the scanned directory (config, SQLite DB,
  cover cache, parsed-content cache) — the library must stay self-contained and portable
  with the books it indexes.
- **Config** is TOML at `.shelfgauge/config.toml`, created with defaults on first run.
  CLI flags override it. The port is fixed (default `8742`): if it is busy, exit with a
  clear error — never silently fall back to another port (a changing port changes the
  browser origin).
- **Live configuration**: the server shares one `config::LiveConfig`
  (`Arc<RwLock<Arc<Config>>>`) between the request handlers (`AppState::config()`, one
  snapshot per request), the background scan (`exclude` and the registry are read at
  each `start()`) and the post-scan cleanup (the retention is read when it runs). The
  settings page swaps it as a whole after a save. `[server]` stays as started (the
  `Host` allowlist and `Urls` are built once): `AppState::server()` keeps the running
  values, and the live config always carries them. The body limit of user writes is a
  middleware reading the current `max_note_length` (wrapping the body in
  `http_body_util::Limited`, 413 when exceeded), not a `DefaultBodyLimit` fixed when
  the router is built.
- **Config write path** (`config::edit`): the settings form covers the editable keys
  (`edit::FIELDS`: label, kind and bounds; hints come from the comments of
  `DEFAULT_CONFIG_TOML`). A save parses the form into a `Config` with per-field errors
  (exclude patterns compiled as the scanner does), edits the file with `toml_edit` —
  only keys whose value differs from what the file gives now, keeping comments (also
  after a value), order and unknown keys — validates the new text with
  `Config::from_toml`, and writes it atomically (temporary file with the old
  permissions, renamed; a read-only file is refused). The form carries an xxh3 hash of
  the file it was rendered from; a different file on disk is a conflict (409). One
  save at a time (a lock in `AppState`). Errors shown in the browser carry no paths.

  | Section          | Takes effect                                        |
  | ---------------- | --------------------------------------------------- |
  | `[library]`      | at once (next request)                              |
  | `[reader]`       | at once (the split runs per request; block ids and deep links do not depend on it) |
  | `[annotations]`  | at once (limits on the next write, retention at the next cleanup) |
  | `[scan]`         | at the next scan; the page counts the books that would leave the index (`storage::stats::leaving_books`) |
  | `[server]`       | after a restart, on a page of its own: Settings → Server; `base_path` only in `config.toml` |
  | `[hub]`          | at once, on Settings → Hub; the `window_*` keys only in `config.toml` |
- **Scanning runs on every start, in the background**: the server starts immediately and
  serves the existing index while the UI shows progress. Also: a "Rescan" button, a
  re-read (`Scanner::reread`, from the settings page: every file and archive counts as
  changed, so all books are parsed again),
  `--no-scan`, a `shelfgauge scan` subcommand (index and exit) and `shelfgauge errors`
  (list the books that could not be read, with the reason). One scan runs at a
  time on its own thread (`scanner::BackgroundScan`). Ctrl+C stops accepting requests,
  cancels the scan and waits until the writer has committed what it received; a second
  Ctrl+C exits at once.
- **Scanner is incremental and crash-resistant**: check `(size, mtime)` before hashing;
  for `.zip` archives compare per-entry `(size, CRC32)` from the central directory so only
  changed entries are re-parsed; catch per-book parse failures so one broken book never
  aborts a scan (it's recorded with an error status). Zip entries are identified by raw
  name bytes (old archives use CP866 names without the UTF-8 flag; display names are
  decoded UTF-8 → CP866 → windows-1251 → CP437). Nested archives are
  skipped; an `.epub` or `.fbz` inside a `.zip` is a book (a book file whose zip
  structure its parser reads itself, not an archive container; only `.zip` is an
  archive, so `.fb2.zip` stays an ordinary archive). Each archive records the
  formats it was listed for (`containers.listed_formats`, schema v3): when a format is
  added, unchanged archives are listed again (central directory only), so their books of
  the new format are found while known entries are not parsed again. Removed books get status `removed` instead of being deleted.
  An archive's entries are parsed in parallel jobs, at most `threads × 4` per archive:
  every job opens the archive and parses its central directory, so many small jobs on a
  huge archive would be quadratic.
- **Enabled formats**: `[scan] formats` (default `fb2`, `epub`, `txt`; `html` is known
  but opt-in) builds the
  scanner's registry (`Registry::with_formats`; unknown names are a config error).
  Taking a format off the list makes its files invisible to the walk, so their books
  are marked removed (annotations survive by the usual retention); putting it back finds
  them again (moved-book matching keeps their ids), and archives are listed again thanks
  to `listed_formats`.
- **"Not a book" is an outcome, not an error**: a parser returns
  `ParseErrorKind::NotABook` for a file of its format that is not a book (a short text,
  `readme.txt`). The scanner records nothing for it (`ScanSummary::not_books` counts
  it); a plain file's container row is kept without a book, so an unchanged file is not
  read again. A book that later turns out not to be a book is marked removed. Parsers
  get the file name for this (`BookParser::parse_metadata_named`).
- **Parser upgrades reach failed books**: each book row records the `PARSER_VERSION`
  that wrote it (`books.parser_version`, schema v2). A book that failed with an older
  parser is parsed again by the next scan even if its file is unchanged; books that
  parsed are left alone. DRM-protected books (status `protected`, schema v3) are not
  failures and are never parsed again.
- **Scan safety**: an archive's real `(size, mtime)` is committed only after all of its
  books (a sentinel mtime marks it unfinished), a plain file's container and book are
  committed together, so an interrupted scan is completed by the next one. Books are
  marked `removed` only after a complete, uncancelled walk, never below an unreadable
  directory, for an archive that cannot be listed, or after a transient read error.
  Symlinks are not followed; non-UTF-8 paths are skipped with a warning.
- **Content identity across kinds** (schema v4): plain files also record a CRC32
  (`containers.crc32`), computed while the file is read for its hash, so the size and
  CRC32 of a book's bytes compare plain files with zip entries (identical copies, see
  *Library statistics*). A plain file recorded before has a hash but no CRC32 and is
  read once more by the next scan (hash unchanged, not parsed); a file that could not
  be read has neither and is not retried. Every scan, finished or cancelled, is
  recorded in `scans` (times and the `ScanSummary` counts).
- **Moved/renamed files** are re-matched during a scan: plain files by `content_hash`, zip
  entries by `(size, CRC32)` (before any decompression); a unique match keeps the book id
  and updates its location, ambiguous matches create new rows. The content hash is
  xxh3-128 and is stored on the book row, so it stays valid when a path is reused. Moves
  between a plain file and an archive are not matched (new id). Opening a book whose file
  is gone shows a "rescan" message, not a server error.
- **SQLite access**: WAL mode; the scanner parses in parallel (`rayon`) and sends results
  to a single writer thread that writes in batched transactions (plain threads, not
  async); web handlers use a small read-connection pool (`r2d2_sqlite`) and
  `spawn_blocking`. Search uses FTS5 (`unicode61`, prefix queries; `unicode61` does not
  fold `ё`, so indexed text and queries map `ё` → `е`; no stemming in v1). Paths are
  stored relative to the library root as `/`-separated TEXT; schema changes are
  append-only migrations (`PRAGMA user_version`; local indexes already exist). Migrations
  run with foreign keys off (a table rebuild would otherwise cascade-delete the rows
  referencing it) and must pass `foreign_key_check` before their commit.
- **Parser threads need a large stack**: `roxmltree` recurses once per XML nesting level
  and a stack overflow aborts the whole process, so the XML-based parsers (FB2, EPUB
  documents) reject nesting deeper than 256 levels, and every thread that runs a parser (rayon pool, blocking workers) is
  created with `format::PARSER_STACK_SIZE` (16 MB) of stack.
- **Encoding detection** (`format::encoding`): BOM → (mostly) valid UTF-8 →
  `chardetng` (windows-1251, CP866 and KOI8 recognized; KOI8-R is reported as KOI8-U,
  which decodes Russian identically). FB2 inserts its own steps: BOM → UTF-16 pattern →
  XML declaration (`encoding_rs`) → fallback (valid UTF-8, else `chardetng`). The declaration is not
  trusted blindly: it is overridden when the bytes contradict it. `roxmltree` ignores the
  declared encoding, so the decoded text is parsed as is.
- **Unbalanced tags are repaired**: when strict parsing fails only on the tag structure
  (`UnexpectedCloseTag`, `UnclosedRootNode`, `UnexpectedEndOfStream`), the tags are
  rebalanced (stray close tags dropped, unclosed elements closed; comments, CDATA and
  attribute values untouched) and the text is parsed again under the same limits.
- **Robustness tests**: `tests/mutation.rs` is an in-tree mutation fuzzer (seeded, no
  extra dependencies) that runs corrupted FB2 files (plain and as `.fbz`), EPUB books
  (mutated documents re-zipped, or a corrupted container) and plain text (mixed
  encodings, control characters, huge lines) through parse → split → render and corrupted zip
  archives through listing and reading; long runs via
  `SHELFGAUGE_FUZZ_ITERATIONS`.
- **Format abstraction is two layers, and must stay that way as formats are added**:
  - *Container layer*: resolves raw bytes to parse (bare file vs. one entry of a `.zip`),
    independent of ebook format.
  - *Format layer*: a `BookParser` trait (one impl per format: FB2, EPUB, TXT, HTML) producing a
    common `BookMetadata` / `BookContent` representation. The viewer must only depend on
    `BookContent`/`BookMetadata`, never on format-specific details.
  - Shared pieces of the format layer: `format::zipbook` (the limited in-memory reader
    of zipped books: entry count, per-entry size and ratio, total size), used by EPUB
    and `.fbz`; `format::encoding` (BOM, in-band declaration checked against the
    bytes, UTF-8, detector); `format::sections` (a flat list of items and cuts → the
    section tree with the rules for titles, used by EPUB, TXT and HTML);
    `format::xhtml` (the XHTML → items converter, notes, anchors and links, the XML
    pre-pass, path resolution; images through a `Resources` trait), used by EPUB and
    HTML.
  - The format set is final: FB2 (+ `.fbz`), EPUB, TXT and (0.10.0, opt-in) HTML.
    Fixed-page-layout formats (PDF/DjVu), MOBI/AZW3, FB3, DOCX/RTF/ODT and comics are
    out of scope.
- **FB2 zipped** (`.fbz`, or a `.fb2` whose bytes start with a zip signature): the FB2
  parser unzips the first `.fb2` entry (else the first entry) with `format::zipbook`.
- **EPUB** (`src/format/epub/`, EPUB 2.0.1 and 3.x): the parser opens the OCF zip from
  the bytes it is given, with its own limits (entries, per-entry size and compression
  ratio, total unpacked size), follows `META-INF/container.xml` to the package document
  and reads metadata (`dc:*`, EPUB 3 refinements and EPUB 2 `opf:` attributes, series
  from `belongs-to-collection` of type `series` or Calibre's meta, cover from
  `cover-image` / `meta name="cover"`; scanning never reads the spine). XHTML goes
  through a pre-pass (DOCTYPE removed, XHTML 1.x named entities made numeric, invalid
  characters dropped, undeclared prefixes declared) before `roxmltree`. The linear
  spine documents become one main body: wrapper elements are not blocks, a run of inline
  content is one paragraph, sections are cut at the navigation document's entries (NCX
  for EPUB 2; headings or spine documents as fallbacks), headings at a cut become the
  section title, else the entry's label is the section's navigation-only title.
  Footnotes (`aside`/elements typed as notes), note collections and non-linear documents
  form a notes body, one section per note (a non-linear document with several headings
  of one level that have text under them is cut at those headings, as converted FB2
  books keep every note under its number; a title heading before them names the
  notes). Every element id is an anchor key `path#id` bound to the first
  block completed after it; links are rewritten to those anchors (unresolvable ones
  become text). CSS, scripts, fonts and remote resources are ignored; only known raster
  images are kept (SVG never). The model gained lists, list items (containers),
  preformatted text, rules and line breaks; FB2 never produces them, so its numbering
  is unchanged.
- **TXT** (`src/format/txt/`): decoded with `format::encoding` (no declaration step),
  line ends normalized, controls dropped (a form feed is a paragraph break). One
  paragraph *style* per file from statistics: *indented* (lib.ru: a paragraph at each
  indented line), *blocks* (Gutenberg: blank-line separated, hard-wrapped lines joined)
  or *lines* (one paragraph per line); runs of short non-prose lines become verse (one
  paragraph with line breaks), `* * *`-like lines rules, paragraphs over 100 000
  characters are split at sentence ends. Heading-like lines (
  `Часть|Книга|Том|Part|Book| Volume` + number: rank 1; `Глава|Chapter` + number, prologues and the like, lone
  numerals when there are 3+: rank 2; set apart by blank lines; a following short line
  is the chapter's name) cut sections through `format::sections`; candidates with no
  text before the next heading of the same or a higher rank are a table of contents and
  stay text. Metadata only from the file name (`Author - Title`); less than 2 000
  characters of text or a name like `readme`/`license` → not a book. Only existing
  block kinds are produced, so FB2 and EPUB numbering are untouched; a golden test pins
  the TXT mapping.
- **HTML** (`src/format/html/`, opt-in): bytes → text (BOM, `<meta charset>` /
  `http-equiv` prescan of the first 1 024 bytes checked against the bytes, UTF-8,
  detector) → `html5ever` into our own arena DOM (`dom.rs`: index-linked nodes, O(1)
  tree operations, no recursion; not `scraper` — selectors and CSS parsing we do not
  need — and not `markup5ever_rcdom`, which is test-only). The text is fed in 64 KB
  chunks and parsing stops with an error when the tree gets deeper than 512 (the HTML
  tree builder scans the open-element stack, so deep nesting is quadratic) or has more
  than 1 M nodes (memory). In `.xhtml` files (XML declaration or XHTML namespace)
  self-closed raw-text elements (`<title/>`, `<script .../>`) are expanded first, and
  the XML declaration's encoding is used when there is no `<meta charset>`. The body
  is serialized as well-formed XHTML (`serialize.rs`: names validated, Word's `o:p`
  unwrapped, only `epub:`/`xlink:` attribute prefixes, `<a name>` → `id`; scripts,
  forms, SVG/MathML, `pagenum` spans and link-dominated `nav`/`header`/`footer` left
  out; nesting below 128 flattened to text) and converted by `format::xhtml` as one
  document without images. A `<pre>` with more than 50 lines or most of the text goes
  through the TXT paragraph and heading rules, its `<h*>` elements as forced headings.
  Section depth = rank of (heading level, part-like keyword) — Gutenberg uses `h2` for
  both books and chapters; a heading right after a higher-ranked one continues its
  title unless it is itself a heading line; a single top-ranked heading that is not
  part-like (the book's title in `<h1>`) starts no section. Metadata from Dublin Core metas,
  `author`/`description` metas, `<html lang>`, else `<title>` patterns. Less than
  5 000 characters of text or more than half link text → not a book. html5ever panics
  are caught in the parser.
- **UI is server-rendered** (askama templates, hand-written CSS/JS, assets embedded in the
  binary; no SPA, no Node). Layout is inspired by mdBook: collapsible left sidebar + main
  area + top bar + color themes. **Nothing is copied from mdBook** (MPL-2.0) — only the
  idea; no icon fonts. The only bundled third-party files are the reading fonts
  (`assets/fonts/`, SIL OFL 1.1, the authors' files unchanged, each with its `OFL.txt`;
  `SOURCES.txt` there names their origin); the UI itself uses system font stacks.
  - *Library mode*: sidebar groups books by author or by folder (switchable; a `.zip` is a
    virtual folder). Sidebar is paginated/lazy, never rendered in full: each level is a
    server-rendered HTML fragment (`/sidebar/...`) fetched when a node is expanded, and
    every page renders the path to its author/folder/book already expanded (askama has
    no recursion, so levels are rendered bottom-up into strings). Main area shows the
    book card; every page also works without JavaScript.
  - The pages are divided as the hub reader's are (V3 Phase 53.7), by the tabs above
    them (`Section` in `web/layout.rs`, `.page-tabs`): the **Bookshelf**
    (`/bookshelf`; `/` shows it too, or leads to Explore while it is empty, V3 Phase
    56.10) is what the person reads (Currently reading, On the shelf, Family is reading); **Explore** (`/explore`) is what the library has (recently added, the
    figures), with the lists, book cards, search and statistics
    under it. Both are there with or without a hub account. At the end of Explore admins
    have **Next steps** (`NextSteps` in `routes/library.rs`): the hub, the phone, the hub
    password, both recovery codes, each marked once done; it folds like the Bookshelf's
    lists (`details[data-fold]`) and never goes by itself. The page asks no hub: whether
    there is a password and an own code the hub tells this computer as the person's device
    after a sync (`has_password`, `has_recovery` of `GET /api/account`, never told to the
    library's token), kept in memory (`AppState::hub_secrets`). The **Dashboard**
    (`/dashboard`, V3 Phase 56.2, below) is for admins. The settings and My profile
    show the tabs with none current; the reading view has none. The frame (the sidebar,
    its button, the column) is the same under every tab, so nothing moves between them. **On the shelf** comes
    from the profile's own `hub_shelf` (`routes::shelf::cards`), without the books
    already under Currently reading; a book the library does not have is shown without
    a link. Under Currently reading, `routes::shelf::mark_reading` names the books that
    are not on the person's phone ("Only on this computer", or the shelf's state) and
    gives admins **Read on phone**: the hub reader's Bookshelf has only the books sent
    there, and positions of other books are not synced. Nothing is marked without an
    account on the hub. Rescan returns to Explore.
  - The sidebar mode is a cookie (the server must know it to render the sidebar;
    cookies ignore the port, so libraries on one host share it); the theme is stored in
    the profile (0.15.0, see Profiles) and rendered on `<html>`; a small blocking script
    in `<head>` applies the browser's own layout state (the CSP allows no inline scripts
    or styles, and all URLs reach the scripts through `data-` attributes so `base_path`
    keeps working).
  - Scan progress is polled (`/scan/status`, JSON), not streamed: an open SSE
    connection would hold up the graceful shutdown.
  - *Library page* (0.12.0): "Currently reading" as cards (cover, progress bar),
    the 8 books added last (status `ok`, by id: rows are never deleted and
    `added_at` is set only on insert, so ids follow it without sorting the table), one
    line of figures (books, authors, size on disk) and, for those without the
    Dashboard, a notice only when something needs attention (failures and DRM link to `/errors`, identical copies to
    `/duplicates`). Only cheap queries; the identical copies come from the statistics
    cache.
  - *The Dashboard* (V3 Phase 56.2; `routes::dashboard`, `routes::dashboard_hub`): what
    waits, the state of the library and its hub, and maintenance; the settings keep what
    is set once. **Needs attention**: requests for the catalog, conversations without a
    reply, a suspension, the deletion as unused, the operator's notices of the last 7
    days and the hub's message to everyone, unreadable and protected books, identical
    copies. Then the cards Library, Hub, People and Other libraries, **Maintenance**
    (Rescan, Re-read all books, Clear the content cache, Export annotations) and the
    last 5 entries of the admin log (all on `/dashboard/log`). Lists and forms are on
    pages of their own: `/dashboard/readers`, `/dashboard/letters`, `/dashboard/hub`
    (asks the hub live). `GET /settings/readers` (0.27.0) redirects.
    The number on the tab (`AppState::waiting`, an atomic: the layout reads it on every
    page and must not lock `userdata.sqlite`) counts requests without a decision and
    conversations without a reply that can still be answered and are not marked **No reply
    needed**; counted at the start, after each round, and after a decision, a reply, a
    mark or a deletion.
    The page never waits for the hub: `web::hub_state` keeps the last state in memory
    with its time, asked again in the background when an admin opens the page and it is
    older than 5 minutes (one question at a time), and when the watcher sees another
    `state` mark (see Held calls). Without a hub no call is made.
  - *Library statistics* (0.12.0, `/stats`, `src/storage/stats.rs`): counts, sizes,
    bars for formats, languages, genres, top series and authors, index health
    (last scan, failures, DRM, duplicates, no cover, no author) and reading and quotes
    (from `userdata.sqlite`, only books whose content key is live). The composition
    counts readable books (status `ok`); failed and protected books count in the index
    health. Each figure links to its list (`/books?format=|language=|genre=|missing=`,
    title order, the same condition, so a list's length is the figure). The whole
    result is computed in a few hundred milliseconds to about a second on 100 000
    books, so it is cached in `AppState` and dropped when a scan is recorded (keyed by
    the last `scans` id, which also notices a `shelfgauge scan` run beside the
    server). Bars are CSS: the width is one of the classes `w0`…`w100` (steps of 5),
    since the CSP allows no inline styles; the reading progress bars use them too.
    FB2 genre codes get names from the schema's list (`src/format/fb2/genres.rs`);
    unknown codes and EPUB subjects are shown as they are.
  - *Duplicates are reported, never merged or hidden* (`/duplicates`): identical copies
    share size + CRC32 (across plain files and archives; copies with one content key
    already share annotations and the reading position); probable duplicates share the
    normalized title (`sort_title`) and a non-empty author set with at least two
    contents (only titles that occur more than once are examined, via the
    `books_sort_title` index). Books without an author are never matched by title.
  - *Reading mode*: sidebar shows the book's TOC (one entry marked: the section at the
    top of the screen, followed while scrolling); main area shows one part of the book as
    HTML, rendered from `BookContent` (never directly from FB2). Splitting into parts is
    configured in `[reader]` (`none` / `section` / `size`, cut at block boundaries).
    A part is a contiguous range of block IDs, cut only between whole top-level blocks
    of a section (a poem or cite is never split); `section` cuts at sections up to
    `section_depth`, merges title-only parts and small untitled parts (front matter)
    into the next one and never splits a notes body per note. In every mode a part
    longer than `max_part_size` characters is cut into equal pieces ("Title (1/3)"):
    as few as the limit allows, each cut at the block boundary nearest to an equal
    share, so no short remainder is left; in `size` mode a part shorter than a quarter
    of `part_size` joins its neighbour.
    `?at=b<n>` redirects to the part URL with `#b<n>`.
  - *Search within the book* (0.11.0): in reading mode the top bar's search field
    searches the open book; the results fill a fourth sidebar tab (a magnifier and
    the number of matches), which exists only while there is a query. No index: the
    query and the rendered text of every leaf block are normalized (lowercase one code
    point at a time, `ё` → `е`, `ς` → `σ`, Latin letters without their diacritics
    (`é` → `e`, a combining mark after a Latin letter dropped, as `fold_full` folds the
    catalog; `й` stays), `’ʼ` → `'`, soft hyphens and zero-width
    characters dropped, whitespace runs → one space; `annotations::find` in the core
    crate) and
    matched as plain substrings, never across two blocks; a map leads back to the
    original code points. The normalized text of the whole book is built on its first
    search and kept in the book's `BookText`, which stays in memory with the parsed
    book. At most 500 results are listed (a note gives the total), grouped by section (notes
    as "Notes"), each a snippet linking to `read?part=<n>&find=<query>&hit=<k>#<block>`.
    `GET /book/<id>/find?q=` returns the results as a fragment for the live search;
    without scripts the form submits to the read page, which renders them. Below
    `48rem` the field is shown as a magnifier like the top bar's buttons (the field
    itself, so a tap opens the keyboard; accented while it holds a query, `:has`), and
    covers the whole top bar while focused (`:focus-within`), with ✕ (`reader.js`:
    clears the search); Enter searches and leaves the field, so the results are seen;
    while it is focused the top bar stays in focus mode. The reader
    highlights the part's matches with the same rules (`assets/reader.js`; both sides
    are tested with `tests/fixtures/find/normalize.json`), and a page reached from a
    result does not move the reading position. Queries are not logged. Full-text
    search across the library is out of scope: indexing every book's text would cost
    far more than it gives.
  - Content comes from `.shelfgauge/content/` (keyed by the indexed content identity:
    a plain file's hash, a zip entry's size + CRC32), else the book is read, verified
    against that identity (a mismatch asks for a rescan) and parsed; loading, splitting
    and rendering run on a thread with the parser stack. A few parsed books are kept in
    memory for part changes and images, each with its rendered text (`BookText`,
    built when first needed). Source-format anchors are resolved to block
    IDs and never emitted as HTML ids.
  - **Block IDs** are the block's ordinal in document order (`b1234`), counting every
    block (the exact rule is documented in `format::model` in the core crate and pinned by a golden
    test, with a second golden test for the EPUB mapping). Each FB2 `<body>` is a root
    section (main body first, then notes bodies); an EPUB has one main body and at most
    one notes body. They must be deterministic and **must not depend on the split setting**; deep
    links address a block (`?at=<block-id>`) and the server resolves the part. Cached
    `BookContent` carries a `parser_version`; bumping it invalidates the cache.

## Annotations (0.6.0)

Code: `src/annotations/` (`store`, `export`, `attach`; `text`, `anchor` and `find` are
in the core crate), `src/web/routes/annotations.rs`, `assets/reader.js`/`reader.css`.

- **One entity**, the annotation (UI: "Quote"; "mark" in the code), replaces bookmarks,
  notes and quotes: the **selected text is immutable** (it is the quote and the anchor's
  fingerprint), a separate **note** is editable and optional (bookmark name / note
  body). An annotation with no selection is a **bookmark** on the place the reading
  position keeps (the first whole line at the top: block and offset, a point anchor;
  making one also saves the reading position there; both are measured from the page's
  top at rest, so a top bar shown for a moment does not count; note optional; the
  automatic label is the text from the bookmark's place, the section title only when
  there is none; the quote keeps up to 32 code points before the place as `prefix`
  and 64 from it as `suffix`, found again as `prefix + suffix` in a leaf, a bookmark at
  a block's start by its start as before). Links to bookmarks and quotes carry the
  place in the block (`o=`) and open that line.
  An annotation with no selection and the flag `place_note` (since 0.25,
  `userdata.sqlite` v11) is a **note on a place**: anchored like a bookmark, its note
  required (a blank one is refused on create and edit, `422`), listed after the quotes.
  No other `kind` field: bookmarks (empty text), quotes (non-empty text) and notes on
  places are one model shown as three lists. A bookmark with a note (named on the book
  card) stays a bookmark. In sync records the key `place_note: true` is written only
  when set, so other records keep their bytes; a 0.24 library ignores it.
- **The server owns annotations.** They live in a separate SQLite file,
  `.shelfgauge/userdata.sqlite` (own migrations), not in the index DB: the index can be
  rebuilt by rescanning, user data cannot, and the scanner's single writer stays alone.
- **Anchors**: book content key (the same identity as the content cache: plain file hash,
  zip entry size + CRC32), block range with code point offsets into each block's
  rendered text, plus the selected text with a short prefix/suffix as fingerprint. A book
  is matched by content key, so annotations survive rescans and moves that keep the
  content; when the content changes they are kept as orphans, never deleted, and are
  re-attached lazily when a matching book (same `book_id` hint, or same title and
  authors) is opened and at least 80 % of their texts are found in it; the rest are
  marked "place not found". Annotations of a book removed from the library are
  soft-deleted by a cleanup step after every complete, uncancelled scan (unless a book
  with the same title and authors exists), restored if the book comes back, and purged
  after `removed_book_retention_days` (default 30). There is no orphan management UI.
  The stored `book_id` is only a hint. A selection lies within one part; text and note lengths are
  limited by `[annotations]` in the config (`max_text_length`, `max_note_length`,
  10000 characters by default).
- Ids are UUIDs and deletion is soft (`deleted_at`), so the V2 hub (below) can sync
  into this table later.
- **UI**: `reader.js`/`reader.css` load only on read pages; selecting text offers
  "Quote" (saved at once) and "Note" (a form for the note; a quote's note is also
  added or changed later from the Quotes tab, `POST /annotation/{id}/note`, `?note=` in
  the hub reader);
  saved annotations are highlighted on the client; a bookmark is one action (button or
  `B`); a note on a place is the pencil in the top bar or `w` (the note form of a
  quote, in the bar on a touch screen; the place is taken when it opens). The reader
  sidebar has tabs Contents | Bookmarks | Quotes, the notes on places under "Notes"
  at the end of Bookmarks (the start of each note; the note panel has "Go to the place")
  (no Contents tab when the book has no titled sections or
  notes). Bookmarks are listed in book order, named by their place
  and section (`37% · Chapter I`, or the one that is known, else `Bookmark`;
  `Lists::new`, `bookmark_label`; no number, so deleting one renames no other), the start of the line at the place as a muted second line. A
  note written to a bookmark (its pencil in the list) makes the same record a note on
  its place, and an emptied note makes it a bookmark again (`store::set_note`,
  `setNote` in the hub reader); the top bar's bookmark button and the status line's
  ticks show bookmarks only. The book card lists bookmarks, quotes and notes in three
  `<details>` blocks with plain-form edit/delete; the counts of a book's annotations
  put the notes on places with the bookmarks.
  Lists are server-rendered and work without JS. Writes are a separate route group
  behind the Origin check.
- **Export**: one Markdown file per book in `.shelfgauge/annotations/`, regenerated
  atomically from the DB after every change, **one way only** (edits to the file are not
  read back): bookmarks first (named by their section,
  `- [Chapter I](link) — <the start of the line>`), then quotes grouped by section with their notes, then
  the notes on places (section `## Notes`), and `?at=b<n>`
  links.
  `shelfgauge annotations export` rewrites all files; generated files carry a marker
  comment and only marked files are ever removed.
- **Export and copy in the reader** (the Quotes tab, both readers): the lists'
  template carries the book's quotes and notes as text (a hidden
  `<textarea class="export-text">` with the file's name in `data-file` and the export's
  head in `data-head`, and on each quote `data-copy`, `data-export` and
  `data-section`),
  rendered by `shelfgauge_core::annotations::export` (`unlinked`, `copy_text`, and the
  parts `unlinked` is made of: `unlinked_head`, `section_heading`, `quote_record`;
  `linked` is the export files' form above) through `Lists::export_text`,
  `Lists::copy_text` and the like, on the server or in the hub's WASM module, so both
  readers give the same text, offline too. The form: no links, no bookmarks, no marker; each quote's
  text as it is, its note a paragraph starting with `Note: `, records divided by
  `***`, the notes on places last with the start of their place. Each item of the
  Bookmarks and Quotes tabs has a checkbox (`.item-select`, drawn by `reader.css` with
  `appearance: none` and the `#i-check` icon after it, since the CSP allows no `data:`
  images; pale under `hover: hover` until hovered or something is checked) and no
  buttons of its own;
  its note form and delete form stay in the item, without controls, and are driven
  from the list actions (`.list-actions`) in the sidebar head (`.sidebar-tools`, the
  line of the page up and down buttons, under the book link), which the list refresh
  does not replace (it keeps the checked items by `data-id`). `reader.js` shows them
  (JS only; the reader needs it) while one of the two tabs is open and has items:
  Select all (checked, partly or not), Note (exactly one item: opens its note form),
  Delete (after `confirm`, one `source.remove` per item); on the Quotes tab Copy, with
  Export and Delete in the menu behind ⋯ (`.list-more`, a `<details>` that a choice,
  Escape or a click elsewhere closes), so that the line keeps 44 px targets on a
  360 px phone. With nothing checked they take the whole `.export-text`, with one quote
  its `data-copy`, with several the selection put together like `unlinked` from
  `data-head`, `data-section` and `data-export` (`selectionText`; a test in
  `export.rs` checks the same assembly in Rust). Export shares a `text/plain` file named `<Authors> — <Title> —
  quotes.md` through Web Share on a touch screen (`canShare` with files), else
  downloads it; Copy uses `navigator.clipboard` in a secure context, else
  the copy command over a selected textarea (`.copy-buffer`).
- **Reading position** (separate from bookmarks, never in the lists): one server-side
  row per book in `userdata.sqlite` (the first whole line at the top of the screen:
  its block, the code point `offset` of the line's start in it, the block's
  fingerprint, progress), same re-attaching (a moved position starts its block over)
  and cleanup rules. Saved by `reader.js`: reading on (page turns, scrolling by less
  than two screens at once, the next or previous part) counts at once, sent 2.5 s
  after the reader stops and at once on `pagehide` / hidden; a jump (contents, track,
  links, a long scroll, a page opened at a place) only after a dwell time (stray
  jumps do not overwrite it); a page opened from a bookmark, quote or search result
  (`from=mark`, `hit=`), or a jump to one within the part, holds it until the reader
  has read on a page past that place; never inside notes bodies, never the place
  already saved (the read page carries it as `data-saved-position`, so opening a book
  without moving does not overwrite a newer position from another device). Leaving
  through a link waits briefly for the save; pages with Continue links reload when
  shown from the browser's page cache. The place shown is also kept in the history entry
  (`sgReading` in `history.state`, at every stop and when the page is hidden): a page the
  browser dropped while hidden and loads again by its address opens there, and when
  that is not the saved position it holds it, as a bookmark does. Last write wins; a save always gets a time
  after the stored position's (`max(now, stored + 1)`, the hub reader's `changedAt`
  likewise), so a place read here wins over a position pulled from a device whose
  clock runs ahead. A deep link's target block flashes (the highlight fades). The book card offers "Continue reading"
  (`?at=b<n>&o=<offset>`; the redirect keeps `o` for `reader.js`, the fragment opens
  the block without JS) / "Read from the start" and shows progress; an explicit
  `?at=` always wins. A change of the window's width keeps the top line.
  `[reader] remember_position` turns it off.
- **Currently reading** (the Bookshelf): the books with a position and no finished
  mark (whatever their progress), most recently read first, up to
  `library.reading_list_size`, only books whose content key is live in the index.
  The finished mark (0.23.0, userdata schema v9) is `reading_positions.finished_at`
  (Unix seconds, `NULL` = not finished), a toggle (`POST /book/{id}/finished`,
  `finished=1|0`, on the list and on the book card): it never changes the progress,
  bumps `updated_at` (so it syncs as a position change), and a saved position keeps it
  (reading a marked book does not unmark it); only a book with a position can be
  marked. The migration marked the positions at progress 1000 (the old **Mark as
  finished** set it) at their `updated_at`. "Family is reading" and the statistics
  use the mark too. "Clear list" sets `reading_positions.dismissed_at` (userdata
  schema v2) and keeps the positions; the next saved position (reading again, not
  re-attaching) clears it.
- **Implementation notes.**
  - Offsets count code points of a block's *rendered text*, which must equal the
    browser's `textContent` of `id="b<n>"`: containers concatenate their children with
    no separator, tables their cells, an image contributes only a non-blank caption
    (`annotations::text::rendered_text`, pinned by a test that renders books and
    compares). Selections are anchored in leaf blocks; quotes spanning blocks join them
    with `\n`. The client only sends block ids and offsets (converting UTF-16 to code
    points); the server derives `text`, `prefix`/`suffix` (32 code points) and the
    section title, and checks the limits and that the selection lies within one part.
  - The fingerprint search looks for `prefix + text + suffix` (or, for quotes of at
    least 16 code points, the text alone) and takes the match nearest the old block; a
    bookmark is found as a leaf block starting with its `suffix` (64 code points).
  - `userdata.sqlite` is one connection behind a mutex, used on blocking threads; the
    web handlers combine it with a pooled index connection. Removed-book cleanup runs
    as a hook of `BackgroundScan` (and after `shelfgauge scan`) only after complete,
    uncancelled scans; it also refreshes export files (renamed books, new orphans).
    Export files are named `<Authors> — <Title> (<8 hex of xxh3(key)>).md` and are not
    rewritten when unchanged.
  - Verified: the CSS Custom Highlight API is Baseline 2025 (Chrome, Firefox, Safari);
    without it, `reader.js` wraps text nodes in `<mark>` (offsets are unaffected). A
    same-origin `fetch` with `keepalive` on `pagehide` is a normal POST and carries
    `Origin` (Fetch standard, "append a request `Origin` header"; our
    `Referrer-Policy: same-origin` does not null it), so it passes the Origin check.
  - Write routes: `POST /book/{id}/annotations` (JSON), `/annotation/{id}/note` and
    `/annotation/{id}/delete` (JSON for the reader, forms with a local `back` URL and
    303 for the card), `/book/{id}/position` (JSON); request bodies are limited by
    `web::write_body_limit` (derived from `max_note_length`).
- Reader settings (font family: the system sans or serif stack, or one of six bundled
  reading fonts — Literata, PT Serif, Merriweather, Lora, Inter, JetBrains Mono — under
  family names of our own (`sg-…`) that fall back to a system stack; only the chosen
  font's four faces are fetched (chosen in the panel from a menu, `select[name=font]`,
  drawn in the chosen font through its `font-*` class; each option has its font's class
  for a browser that draws options in their fonts), a font change waits up to 3 s for its font before keeping the
  place, a late font re-scrolls to the target block as late images do, and the hub's Service Worker keeps a drawn font file outside the shell's
  precache, under its version; size, line height, column width,
  alignment, how long the screen stays on: the Screen Wake Lock API holds it for
  5/10/30 minutes, 10 by default, after the last page turn, scroll, tap or key, and is
  taken again when the page is shown; without the API, over plain HTTP, the setting
  is shown disabled; the background is the color theme) and a focus mode (no sidebar, top bar
  shown when the reader scrolls up (within `HAND_SCROLL_MS` of a gesture or of its last
  scroll; not when the browser moves the page itself), a running head with the current chapter, and a status line of
  constant length with the progress and a track over the whole book with chapter and
  bookmark ticks that jumps on click; while the top bar is shown, page numbers
  instead: of the book and of the chapter of the ticks, a page being a turn of the
  current layout, counted in the open part and estimated elsewhere from the page
  counts of the parts read before, kept per book and layout in `localStorage`, with
  the hub reader's waiting mark beside them; while "Back to text" is shown it takes
  the whole line, with an × that stays where the link led) are
  purely client-side; the server only adds the
  title in effect at the part start (the running head before the reader updates it)
  and positions as shares of the main text in ten-thousandths (`BookText::share_before`: the part's bounds, chapter
  ticks, `data-progress` on bookmark list items) and resolves `?progress=` back to a
  block (`BookText::block_at_share`) with the `?at=` redirect. Settings are
  whitelisted values stored in the profile (0.15.0; `localStorage` before), rendered
  by the server as `data-` attributes on `<html>` that `reader.css` maps to CSS custom
  properties; `theme.js` applies changes at once and saves them to the profile. They affect only the book text on read
  pages and keep the block at the top of the screen in place. The reader is not a
  separate crate.

## Phones (0.16.0)

The same pages serve phones; there is no separate mobile UI and no Node toolchain.
Below `48rem` the sidebar becomes an overlay over a dimmed page (a tap on the dimmed
page closes it and does nothing else, `app.js`), and controls that exist elsewhere leave
the top bar (the name, replaced by a house icon to the Bookshelf; the theme menu; Settings and Rescan move into the avatar menu; in the
reader focus mode). Below `48rem` the reader is always in focus mode, so a phone shows
the status line with the position and the marks: `theme.js` follows the media query
(also after the load, since a browser may apply the viewport meta tag late), the
button, the Aa checkbox, `f` and Esc do not leave it, and the sidebar button opens the
sidebar over the text with the top bar kept; a jump from a sidebar link closes it.
Wider screens keep the browser's choice in `localStorage` (`theme.js`). In focus mode a page
that fits the window (`body` height plus the top bar) keeps the top bar
(`.page-fits`, re-measured on resize and by a `ResizeObserver`): it could not be
scrolled up to bring it back. On touch screens (`pointer: coarse`) every
control, menu entry and list of links is at least 44 by 44 CSS px; links in running text
keep their size. An item of the Quotes tab with two targets (a quote and its note) is
44 px tall as a whole, each target about 30 px across the list's width, so a one-line
quote leaves no gap. On a touch phone the top bar's 44 px buttons have no gaps between
them and the bar's edges are 0.5rem, so a reader's eight buttons fit 360 px. Pages use `viewport-fit=cover` with `env(safe-area-inset-*)` padding.
Notes (`reader.js`, every device): a note link opens the note in a panel at the
bottom (under the text column on a wide screen, above the status line in focus mode)
instead of navigating; a note in another part comes from that part's page (fetched once
per page, parsed with `DOMParser`; the note is the `.notes section` around the target,
without its title and ids), so there is no extra route. "Open in notes" and any other
link in the text to a place in the book remember the reading place in
`sessionStorage`; the page they lead to shows "Back to text" in the status line,
before the track, and in the reader head (the one for screen readers), which returns
to that block. Into another part the way back is `history.back()` when the entry before
is the page left (a token in the return state, copied into `history.state` of the page
it leads to): the browser shows that page from its page cache, so the hub's reader
does not open the book again; the page left keeps its block in its address
(`replaceState`) for a browser that loads it anew. Modified clicks stay plain links.
Page turns (`reader.js`, touch screens only): a tap on the outer 30 % of the text on
either side or a sideways swipe (at least 60 px, mostly horizontal, within 600 ms, not
from the screen edges of 24 px) turns a page; a tap in the middle shows or hides the top
bar in focus mode, and a turn hides it. In focus mode a page starts below the running
head: turns and places put back align the top of the letters' box 4 px below it
(`readingTop`). The fades of the head and the status line (0.75rem) take no room of the
page: they show only while the text is scrolled (`sg-uncovered`), the head's also at rest
over a line it cuts (`sg-cut-top`; `showFades`). A page ends at the start of the text line at the
bottom edge (found from the text boxes across the column), so that line opens the next
page uncut; it is lit up briefly (`.turn-line`; on the last page of a part, where the
turn moves less than a page and the line stays down the page, until the next touch,
wheel, key or mouse press, and put out at once by another width; the reader setting
**Line highlight**, `highlight`: `1`, `off`, `2` or `4`, `data-rhighlight`, sets how long
it is lit, after a turn and after a scroll alike: 1.2 s by default, else 2 or 4 s, the
fade always the last 720 ms; Off lights no line but the last page's). With the edge in the space between two
lines or paragraphs, the first line past it opens the next page (without one near, the
page starts right after the last whole line); a line shown whole at the edge is not
repeated. Only an image or a table at the edge turns a page less one line. A turn back
goes to exactly the page a turn forward came from: each turn forward keeps where it
started and ended (`scrollY`) with the layout then (`turnLayout`: the text's width, font,
size, line spacing and the document's height), and a turn back from where the last one
ended goes to where it started (`turnBack`; turns that do not lead to the page shown, a
swipe let go, a scroll, a jump or another layout, are dropped then). Without one it goes
to the page a turn forward would come from: the line at the top is placed at the readable
bottom edge, so it is that page's cut line (the top of the page may cut a line). It lights
no line, and the cut line is covered as after any turn. A scroll of
the reader's own (all pointers: touch, the wheel, Space/Page Down/arrows, the scroll bar;
started by that input, ended at `scrollend` or 200 ms without scrolling; a wheel's
scroll only by the pause, so its steps are one scroll; the boundary is measured at
every rest, so a wheel step scrolled before its `wheel` event, as without smooth
scrolling, still starts from it), however short (from 2 px), if down lights up the reading
place with the same `.turn-line`, where it is at rest: the line reading goes on from, the
text line after the last whole readable line at the bottom before the scroll (`bottomLine`,
then `lineBeyond` from it; that last line itself when no whole text line follows it: an
image or a table, the end of the part, a short scroll), if it is seen on the page (from
right below the running head or the top bar: a line cut by up to a
quarter of its box, `TOP_SLACK`, is seen). A scroll up, back to what was read, lights no
line, as a turn back does not; nor a scroll when the line has left the screen, during a page turn or a reflow
(`pageTurnUntil`, `layoutScrollUntil`), after a link or button click or a `hashchange`,
during a pinch or a selection (`setupScrollLine`). In focus mode (all
pointers) a page at rest, after a turn or once scrolling has stopped (`scrollend`, else
150 ms without scrolling), covers the text line cut by the bottom edge (`.page-cut`, in
the document down to the screen bottom, re-placed on resize and `visualViewport`
resize), so only whole lines show. At the top, what is left of the line before the page
(it ends by the page's top, its descenders below the running head) is covered the same
way (`.page-cut-top`, `lineAbove`), down to the letters of the first line where the boxes of
the two overlap (tight spacing); a line reaching into the page is not. The bottom edge is the top of the status line, but
at most the visible height less its height: while a browser toolbar slides, the status
line can still be laid out below the screen. The page left is
frozen and slides off like a shutter over the new one, to the left forward, to the right
back: a same-document view transition (`document.startViewTransition`, the scroll in its
update callback; `::view-transition-old(root)` above the new page, 350 ms, a light
shadow; classes `sg-turning`, `sg-turn-forward`/`sg-turn-back` on the root while it
runs). A swipe leads it (`dragShutter`): once the finger has gone 10 px sideways (mostly
horizontal, not from the screen edges, not out of the part) the turn is made under the
picture, whose slide (linear, `sg-dragging`) stands paused and follows the finger
through `currentTime`; let go past a third of the width or thrown (over 0.4 px/ms over
the last 100 ms, at least 60 px far, so a quick twitch turns nothing) it runs on at the finger's speed (at least a tap's), else back with a
negative `playbackRate`, and its `finish` scrolls the page back in the same frame; a
vertical pan under it, a second finger or `touchcancel` take it back. The kept line
lights up once the turn is done. The running head and the status line get their own `view-transition-name` then and
stay, showing the new page's at once. A turn during a shutter skips it
(`skipTransition`) and turns again; such a touch reaches the root, so it turns pages but
opens no link. With the reader setting **Page turn** Fade, and without view transitions,
the text slides 24 px out fading and back in (Web Animations, 80 + 120 ms,
`slide`); nothing with `prefers-reduced-motion` or with Page turn Off (`turn`:
`shutter`, `fade` or `off`, `data-rturn`; offered in the settings panel on touch
screens only). With Fade and Off a swipe turns on letting go. At a
part's end the next part opens, at its start the previous one with `#end` (scrolled to
its end, the hash dropped). The reader article has `touch-action: pan-y pinch-zoom` and
the page `overscroll-behavior-x: none`, so the browser neither zooms on a double tap
nor goes back in history on a swipe; a turning tap cancels its click, and a selection
the browser makes of quick taps is dropped. A tap within 24 px of a link in the text
(a note reference is a tiny target) opens that link instead. Links, controls, an open
note or panel (the tap closes it) and sideways-scrolling tables keep their touches.
On a touch screen a selection stays the browser's, with its handles and its menu, which
a page can neither move nor hide; a tap beside it clears it. A bar made once per
selection, fixed at the bottom of the screen (by CSS, so it holds while the browser's
toolbar slides; lifted above the keyboard from `visualViewport` only while the note is
typed), in place of the status line (`.marking`, the document gets room for it below the
text), has one button, Quote; the range is cached on every change (a tap on the bar may
collapse the selection first). Quote starts the **quote mode** (`startQuoting`,
`quoting`, `:root.quoting`): the selection, widened to whole words (`WORD`), becomes the
`sg-pending` highlight and the browser's selection goes, its menu with it; a tap on a
word (`tapWord`) extends the quote to it, or, inside the quote, moves the nearer end
there; the bar has a hint or the length, Save, Note and ✕. Nothing in the text can be
selected meanwhile; scrolling and swipes work, but a swipe does not leave the part.
While a selection exists or a quote is made (`selecting()`) the reader holds still: no
top bar on a scroll, no cut cover, no page turns by a tap. While the note form is open
the text shows as the `sg-pending` highlight too. Chrome on a touch screen draws the start handle
of a selection from a paragraph's first character under the paragraph's last
automatic hyphen (`hyphens: auto`; the selection itself is right): while such a
selection lasts, that paragraph gets `hyphens: manual` (laid out again once, its first
word in place), and its hyphens come back when the selection ends, not when the start
moves on (Chromium is told by `navigator.userAgentData`). On a desktop Quote and Note sit in a popup
below the selection, shown on `mouseup`. Browser checks:
`.debug/TESTS/mobile_smoke.mjs` (390×844, touch, through an `allowed_hosts` name) and
`.debug/TESTS/selection_smoke.mjs`.

## Security

Local use on `127.0.0.1` needs no login; other devices log into a profile with its
password (`[server] auth = "password"`, 0.16.0):

- **Host header check** against `127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`,
  the bind address and `allowed_hosts` (protection against DNS rebinding); it runs as the
  outermost layer, so it also covers assets and unknown paths. An `allowed_hosts` entry
  without a port matches any port (reverse proxy on 443), one with a port matches
  exactly.
- **Origin check** (CSRF): every request with a method other than `GET`/`HEAD`/
  `OPTIONS`/`TRACE` needs an `Origin` whose authority is on the same allowlist (not
  compared with the request's `Host`, which a reverse proxy may rewrite); a missing or
  `null` Origin is rejected.
- If `bind` is not a loopback address and `auth` is `"none"`, the program refuses to
  start; with `auth = "password"` it refuses to start while no admin profile has a
  password (checked in `main` before binding), so a remote bind never comes up with
  nobody able to manage it.
- **Reach** (`security::classify_reach`, after the Host check): a request is *remote*
  when its TCP peer (`ConnectInfo`, from `into_make_service_with_connect_info`; a
  missing peer counts as remote) is not a loopback address, when its `Host` is an
  `allowed_hosts` name (a reverse proxy on the same computer connects from loopback),
  or when it carries a header that proxies add (`security::PROXY_HEADERS`: `Forwarded`,
  `X-Forwarded-For`, `X-Forwarded-Host`, `X-Real-IP`, `Tailscale-User-Login`; nginx
  rewrites `Host` to the upstream and Apache keeps `ProxyPreserveHost Off` by default).
  Header *values* are never read, so a header can only make a request remote, never
  local. Everything else is *local*. Remote requests are refused with a hint while
  `auth = "none"` (0.15.0 served `allowed_hosts` requests without any login; the
  change is in the changelog). The request span gets `remote = true`. Oneshot tests add
  the peer with `MockConnectInfo` (`tests/common`: `local`, `from_peer`).
- **Auth slot** (`security::require_auth`) on the read, write and admin groups: a local
  request passes to the profile middleware; a remote one needs a *password session*
  (see Profiles) in its cookies, else a page `GET` goes (`303`) to `/login?next=…` and
  fragments and `POST`s get `401` (the same split as the picker's). The picker and the
  login routes sit outside the slot and send remote requests to the login themselves
  (the PIN routes before a try is counted: a PIN is never checked remotely).
- **Admin pages remotely**: `[server] remote_admin = false` by default; the admin group
  then answers an admin on another device with `403` "On this computer only". Readers
  get `403` as everywhere.
- **Login cookie**: `SameSite=Strict`, `HttpOnly`, `Path` = base path; `Secure` when
  the login `POST`'s `Origin` is `https://` (set by the browser, already accepted by the
  Origin check), never from `X-Forwarded-Proto`, so plain HTTP in a private network
  (WireGuard) keeps working. "Remember this device" gives 400 days, else a browser
  session cookie.
- Routes are split into a *read* group, an *admin* group (`POST /scan`, `GET`/
  `POST /settings`, the Dashboard and its pages with the maintenance actions
  `POST /dashboard/reread`, `/dashboard/content-cache` and `/dashboard/export`, profile
  management under `/settings/profiles`: its own page
  since V3 Phase 44.2, every action answering there with `?profile=<code>`; the
  profiles of this computer and the `hub_only` people are two sections, each with its
  form, and a `hub_only` profile's role is not changed there), a *user
  writes* group (annotations, reading position, `POST /reading/clear`, the own
  profile, `POST /logout`), the profile *picker* (`/profiles`, which needs no profile)
  and the *login* (`/login`, `/login/{id}`); the read, admin and write groups pass the
  auth slot, then resolve the request's profile, and the admin group answers `403` to a
  reader (see Profiles) and to a remote admin without `remote_admin`. The admin pages
  are the one place that shows absolute paths (the library root in *About*); error
  messages stay path-free.
- **Settings → Server** (`/settings/server`, `/settings/restart`, 0.21.0; split in V3
  Phase 44.1, `web::routes::server_settings`): the keys that need a restart
  (`[server]` `bind`, `port`, `allowed_hosts`, `auth`, `remote_admin`) are edited in
  the browser, but only on this computer: a remote request gets `403` even with
  `remote_admin`, so nobody can open the library to the network from afar. The new
  values pass `Config::validate` and `Config::from_toml` before
  `config::edit::edit_restart_keys` writes them (comments kept); a stale form (`rev`)
  and `auth = "password"` without an admin password are refused. **Save and restart**
  (said before the button) writes them and restarts at once, a save of the same values
  restarts nothing; **Restart shelfgauge** (`web::Restart`) stops the server
  gracefully and `main` starts the program again with the same arguments (`exec` on
  Unix, else a new process).
- **Settings → Hub** (`/settings/hub`, V3 Phase 44.1, `web::routes::hub_settings`):
  everything about the library on its hub, for admins, in the order it is needed, each
  setting at the same place before and after the registration: the hub's address,
  putting the library on the hub (or, once there, the handle), the
  settings on the devices, the library key, the deletion. The address (`url`, form
  `action=address`) and the other `[hub]` keys (`instance_name`,
  `sync_interval_minutes`, `show_online`, `images`, form `action=save`) are written
  the same way as the Server page's and applied at once (`LiveConfig::set` with `[server]` kept as started:
  `configured_hub` reads the URL at each call, `AppState::hub_client` makes a new
  client for a new URL, the sync worker reads the library and its interval each
  round); a new URL forgets a refusal of the previous hub. Then the registration
  (Phase 44, in the background, the page refreshing itself), **Sharing books** (V3
  Phase 52), a notice while the library is suspended (its state on the hub, the usage,
  probation, the unused date and the operator's notices, is on Dashboard → Hub since
  V3 Phase 56.2), **Change handle**, **Change library key** and **Delete the library on this hub**. The `[hub]`
  keys and the handle change only on this computer (a remote admin sees them
  disabled); the registration, the key and the deletion wherever an admin page opens.
  An admin's Phone and devices before the library is on a hub points here. Its sections
  but the address and the library on the hub fold (V3 Phase 56.5, `<details class="fold">`):
  the folded line says how things stand, a warning included; the section just used
  (`section_of_action`, `section_of_done`) or with something to act on at once is open,
  and `app.js` opens the one a link's `#id` names. The main page (`/settings`) folds the
  same way, its line saying what the section holds: after Save the sections with a change
  are open (`?sections=`), a refused form opens those with an error, and since one Save
  serves them all, `app.js` marks a section with unsaved values `changed` and opens one
  the browser refuses to send (`invalid`); the links to the other settings pages are
  above the form. My profile (`profile.html`, V3 Phase 56.9) has everything of the
  person's own in four sections: Me, Appearance, Sign-in, Phone and devices; the rows of
  Appearance and Sign-in fold (`details.profile-fold`). **Sign-in** has the three secrets
  one under another, each saying where it is asked: the PIN, the library password and the
  hub password with its recovery code. A row whose secret cannot be set now stays and
  says why (one profile, another device, not signed in to the hub here); the server
  refuses the same posts. What the hub knows is not asked for the page
  (`HubSecrets`), so it opens also when the hub does not answer: whether there is a hub
  password is left to the person (an empty current one).
  The lists of the Bookshelf (`details.shelf-fold`, the program's and the hub reader's)
  are open unless folded on this device: `app.js` keeps the folded ones in
  `localStorage` (`shelfgauge-folded`) and restores them, `hub.js` reads the same key. My account in
  the hub reader folds like the settings pages (`foldSection` in `hub.js`): its lines say
  how things stand, a section with something to do now (a reset password, older notes, a
  new device) is open, and a notice links to its section (`/device#keys-<account>`).
- All routes and URLs are built with a configurable `base_path` (reverse proxy on a
  subpath) through one helper (`web::Urls`); `base_path` is limited to unreserved URL
  characters so it is safe in router paths and links.
- Every response carries a strict `Content-Security-Policy` (own scripts/styles only,
  no inline code), `nosniff`, `X-Frame-Options: DENY` and `Referrer-Policy`.
- Files are only ever served by id, never by a client-supplied path. Error messages
  shown in the UI use library-relative paths, never absolute server paths. Covers are served
  only for known image types with a canonical `Content-Type` (the type stored from the
  book file is never echoed, so an SVG "cover" with a script is not served).
- No built-in TLS: remote access goes through a reverse proxy with HTTPS or a private
  network (Tailscale / WireGuard / SSH tunnel). Explore shows the library
  folder only locally.
- **Accepted** (see `.debug/security-review.md`): the login page lists the profiles and
  which of them have a password to anyone who reaches it; a proxy on another machine
  shares one per-address budget among its clients, and one on this computer has none
  (rate-limit in the proxy); browser-session logins have no server-side expiry; an SSH
  tunnel arrives from loopback and counts as this computer.

## Logging (0.14.0)

`tracing` with `tracing-subscriber`, set up in `logging` (lib, so the tests build the
same subscriber) and `cli::init_logging`: stderr only, no log files and no rotation (a
daemon logs to journald or the container log), no metrics endpoint.

- **Filter**: `warn,shelfgauge=info` by default, `-v` debug, `-vv`/`--trace` trace,
  otherwise `RUST_LOG`. At trace level every closed span logs its duration
  (`FmtSpan::CLOSE`); the expensive steps have `debug` spans for it (scan phases
  `walk`, `detect`, `parse`, `write`, `cleanup`; `load` with `read`, `parse`, `store`;
  `find`; `library_stats`; `reattach`), never per block or element. Below trace
  nothing changes (the 100 000-book scan is not slower).
- **Formats**: `--log-format text` (default; ANSI colours only on a terminal and
  without `NO_COLOR`) or `json` (one object per line, the span chain as `spans`). A
  flag, not a config key: logging starts before the config is read.
- **Requests**: `web::trace` is the outermost layer (rejected `Host`/`Origin` requests
  included). Each request runs in an `info` span `request{id, method, route}`: `id` is
  a per-process counter in hex, `route` the matched route template or `-`. One event
  at the end has `status` and `latency_ms`: `warn` for 5xx, `info` for requests over
  one second ("slow request"), `debug` otherwise, `trace` for assets. The span is
  carried to blocking threads (`AppState::db`, `user_db`, `web::blocking`) and to the
  parser thread (`run_with_parser_stack`) together with the current subscriber
  (`logging::in_current_span`). Background scans run in a root span
  `scan{trigger}` (`startup`, `rescan`, `reread`, `cli`), never inside a request's span.
- **Panics**: the panic hook logs them through `tracing` (message, thread, location;
  the backtrace with `RUST_BACKTRACE`) on the panicking thread, so a handler panic
  carries its request id. The innermost layer (`trace::catch_panics`, no extra
  dependency) answers a panicking handler with the internal error page (500), which
  shows the request id as the error id. Parser panics caught by the scanner and the
  HTML parser (`logging::catch_expected_panic`) are expected input failures: logged at
  `debug`, reported with the book.
- **Never logged**: query strings and request bodies (search queries, notes, quotes,
  form values, among them the login form and the password forms of My profile); the
  headers `Authorization`, `Cookie`, `Set-Cookie`; profile names, PINs, passwords,
  their hashes and session tokens (the `shelfgauge-profile` cookie) — profiles appear
  only as `profile = N` (on the `request` span and in the events `profile selected`,
  `profile added`, `pin rejected`, `pin locked`, `pin changed`, `logged in`,
  `password rejected`, `password locked`, `password changed`, `password removed by an admin`,
  `profile deleted`); client addresses are not logged either (`remote = true` on the
  span says a request came from another device); `Profile` and the session `Token`
  have redacted `Debug` output; in V2 device
  tokens, pairing secrets, invite codes, recovery codes and their hashes, keys of any
  kind, public account ids and publication ids (since 0.21.0 also hub passwords,
  login keys, salts, bundles, invite secrets and payloads, the library token, library
  ids, handles and account names: addresses appear nowhere in logs; since 0.22.0 also
  catalog keys, catalog book ids, cover ids, request records and the titles of a
  library's catalog; since 0.26 also the personal key and its generations, key slots,
  pairing payloads, personal records and the backup's records; recovery codes, their
  keys and copies, exports) (`BookKey`,
  `PublicationId`, `PersonalKey`, `Slot`, the hub's
  `Secret` and `AccountId` have redacted `Debug` output; checked for building and
  sealing a publication since 0.17.0 and for every hub route since Phase 24: the hub
  logs route templates, accounts as `account = N`, and no bodies; nor the client
  addresses it reads from `X-Forwarded-For` behind a trusted proxy, since 0.20.0). Books
  are named by id or library-relative path, never by absolute path at `info` and
  above. Untrusted values (`Host`/`Origin` headers, paths from archives, parser
  messages) are logged with `?` (Debug escapes newlines and control characters) or as
  fields, never interpolated with `{}`, so they cannot forge lines in `text`. New code
  uses structured fields (`book_id = id, error = %e`) instead of values in the
  message. `tests/logging.rs` checks the rule at trace level in both formats.

## Profiles (0.15.0)

Several people share one instance and one library; each *profile* has its own
annotations, reading positions and "Currently reading" list, theme and reader
settings. The index, scans, caches and `config.toml` stay shared. A profile is a
person, not authentication.

- **Data** (`profiles` module, `userdata.sqlite` schema v3, v4 since 0.16.0):
  `profiles` (integer id, name 1–32 characters unique ignoring case, color 0–7, role
  `admin`/`reader`, optional argon2id PHC PIN hash, optional password hash and its
  change time, `share_activity`, settings JSON or NULL, sort, created) and
  `profile_sessions` (SHA-256 of a 32-byte random token from `getrandom`, profile,
  created, last seen — written at most hourly, `level` 0 = local / 1 = password,
  `remote`). Sessions from before v4 are local ones. `annotations` and
  `reading_positions` were rebuilt with `profile_id … ON DELETE CASCADE`
  (`reading_positions` keyed by `(profile_id, book_key)`). The migration creates the
  *owner* (id 1, "Me", always admin, cannot be deleted) and moves all existing rows to
  it. At most 64 profiles (16 before V3 Phase 56.12). Per-person store functions take a `ProfileId`; another
  profile's annotation id is "not found". Groups, re-attaching (the threshold counts
  all profiles' quotes; each profile's position moves with its own dismissal), the
  post-scan cleanup and the retention work on content keys for all profiles.
- **Request profile** (`web::profile`): a middleware on the read, admin and write
  groups resolves a `CurrentProfile` extension — the owner while it is the only
  profile (no cookie, no picker), else the session in the cookie
  `shelfgauge-profile` (HttpOnly, SameSite=Strict, `Path` = base path, 400 days,
  `Secure` when the `POST` that set it had an `https://` `Origin`). A remote request has
  no implicit owner and only counts password sessions. Without a session a page
  `GET` gets `303` to `/profiles?next=<local path>`; fragments (sidebar, scan status,
  annotation lists, find, covers, images — told apart by route) and every `POST` get
  `401`, and the scripts reload the page. `next` must be a local path under the base
  path. The extension is also put on the response, so error pages use the profile's
  theme and role; error pages of routes without the middleware (unknown paths, the
  picker) resolve the cookie's profile themselves. A second middleware answers `403` to a reader on the admin routes (built from
  one table that the role test iterates).
- **Picker and PIN**: `/profiles` (a page without the sidebar; tiles are buttons of
  POST forms), `POST /profiles/{id}/select` and `GET`/`POST /profiles/{id}/pin`. Every
  choice starts a new session (no fixation) and ends the sessions in the request's
  cookies. A PIN is 4–8 digits, hashed with `argon2` defaults on a blocking thread,
  one run at a time and outside the user-data lock; after 5 tries without the right
  PIN (malformed ones count) the profile is locked for 30 s, doubling to 15 min, in
  memory (`PinLimiter`). A try is counted before the hash is checked, so parallel
  requests get no more guesses and a locked profile costs no hashing; `422` with the
  tries left, `429` with the wait. Setting, changing or removing a PIN ends the profile's
  other sessions and renews the current token; an admin can remove another profile's
  PIN, `shelfgauge profiles reset-pin` the owner's.
- **PIN and password** (0.16.0): a PIN is not authentication and never makes a
  non-loopback bind allowed; it is asked only locally. The optional password
  (`profiles::password`: 10–128 code points after NFC normalization, no other rules,
  argon2id like the PIN, sharing its one-run-at-a-time lock) is the login from other
  devices: `/login` lists the profiles (without a password: disabled, "On this computer
  only"; with one profile it goes to the form directly), `/login/{id}` checks it and
  starts a password session. The two are independent; a remote request can neither
  change the PIN nor remove its own password. The admin route changes neither the PIN nor
  the password of the admin who asks (`own-secret`): My profile does, with the current one. A
  wrong password counts like a wrong PIN (its own `PinLimiter`), and a non-loopback
  client also has `password::AddressLimiter`: 20 failed logins per 15 minutes per
  address, then every login from it is refused. Setting or changing a password ends the
  profile's other password sessions (the current one and local ones stay); removing
  it, by the person locally, an admin or `shelfgauge profiles remove-password`, ends
  all of them. While `auth = "password"` runs or is in `config.toml` for the next start,
  the only admin password stays (`store::holds_last_admin_password`): removing it,
  making its profile a reader or deleting the profile is refused on My profile,
  Settings → Profiles (`last-admin-password`) and in the CLI (`remove-password`,
  `remove`), since the next start would fail without it. The plan's `POST /profile/password` became the actions `set-password`
  and `remove-password` of `POST /profile`, like the PIN's.
- **Roles**: `admin` sees the Dashboard, Settings, Rescan and Settings → Profiles (add,
  rename, recolor, role, remove PIN, delete with typed-name confirmation and "Export
  first"; the admin's own row, marked **You**, has only the role, the hub's buttons and the
  deletion); `reader` sees neither the gear nor Rescan. Everyone edits their own name,
  color, PIN, activity sharing and settings on My profile (`/profile`). Adding the
  second profile starts an owner session in the admin's browser.
- **Look**: on every page with a profile (since V3 Phase 44.1 also with one profile:
  the way to My profile), an avatar (initials on the profile color) with a
  `<details>` menu (My profile, Phone and devices, Profiles and Hub for admins, on narrow
  screens also Settings and Rescan, which leave the bar; last, Switch profile with
  several profiles or on another device Sign out). `LayoutProfile::signed_in`
  is false only on pages without a profile (the picker, an error without a session). `data-pcolor` on `<html>` sets
  `--accent` and `--on-accent` from a palette of 8 colors defined for each theme;
  color 0 is each theme's own accent, so one user sees no change. Every color has at
  least 4.5:1 against its theme's background and against the text on it
  (`.debug/TESTS/pcolor_contrast.py`).
- **Settings follow the person**: theme and reader settings (whitelist
  `profiles::SETTINGS`, equal to `theme.js`'s `OPTIONS` through
  `tests/fixtures/profiles/settings.json`) are rendered as `data-theme`/`data-r*` on
  `<html>`; `theme.js` applies a change at once and saves it with
  `POST /profile/settings` (JSON, debounced, `keepalive`; a failure shows a notice). Values
  older versions kept in `localStorage` are adopted once: while the owner's settings
  are NULL the page carries `data-adopt`. Sidebar state and focus mode stay in the
  browser (*This browser* on the Settings page).
- **Custom theme and Auto's pair** (Phase 31.8): Custom has two settings that hold a
  color, `cbg` and `caccent` (`profiles::COLOR_SETTINGS`, `#rrggbb` only); Auto has
  `tlight` and `tdark` (enumerated in `SETTINGS`, `AUTO` in `theme.js`). A second tap on
  Auto in the reader's panel (Custom sits under it, first in the dark themes' row) shows
  the other side's theme for now (`flipAuto`): kept in this browser only
  (`localStorage` `shelfgauge-auto-flip`, the system scheme it was made under and when),
  never in the profile, and over when the system scheme changes, after 12 hours, or when
  a theme is chosen; a third tap goes back. All four are
  kept with any theme and by the reading-settings reset, and rendered as `data-*` on
  `<html>`. `assets/palette.js` (loaded before `theme.js`, also in the hub's offline
  shell) derives the whole theme from the two colors in OKLCH, keeping the limits of
  the built-in themes (text 7:1, muted text, accent, error and profile colors 4.5:1;
  a background in the middle band of luminance, where no text can reach 7:1, is moved
  out of it); `theme.js` sets the result by CSSOM (the CSP allows no style
  attributes). With Auto chosen, `data-auto` is set and `data-theme` is the theme
  shown, resolved from `prefers-color-scheme` and followed while the page is open;
  `shelfgaugeReader.choice()` is the choice, and only it is saved. Without JavaScript,
  Custom shows as Dark or Light by `data-cscheme` (the server's luminance of `cbg`) and
  Auto as Light or Dark. Checks: `.debug/TESTS/palette_check.mjs` (26 000 pairs) writes
  the vectors `tests/fixtures/palette/vectors.json`, which `tests/palette.rs` rechecks
  in CI; `.debug/TESTS/theme_custom_check.mjs` runs `theme.js` with a minimal DOM.
- **Family activity**: opt-in per profile (off by default); the others see its
  "Currently reading" books as "Family is reading" on the Bookshelf and "Also
  reading" on the book card. Positions only, never annotations. Statistics show the
  current profile's reading ("Your reading").
- **Export**: the owner's Markdown files stay in `.shelfgauge/annotations/`, other
  profiles write to `.shelfgauge/annotations/profiles/<name> (<id>)/` (renamed with the
  profile, kept when it is deleted; the owner's stale-file sweep never descends into
  `profiles/`).
- **CLI**:
  `shelfgauge profiles list | add <name> [--admin] | remove <name> [--yes] | reset-pin <name> | set-password <name> | remove-password <name>` (`set-password`
  asks twice without echo through `rpassword`, or reads one line from a non-terminal
  stdin, removing only the line break); `shelfgauge annotations export [--profile <name>]`. Unknown names
  are errors that list the profiles.

## V2: hub — books on mobile devices (built, 0.18.0)

Accounts, keys and pairing as described in this introduction are those of 0.18–0.20;
0.21.0 replaced them with libraries, accounts `name@library` with a password, invites
and a library key (see "Libraries and accounts" below).

Agreed 2026-10-14. A user opens a book on a phone (or any other device) in a browser and
reads it even when the computer with the library is off, with annotations and the
reading position shared with the local instance. It replaces the earlier plan of a
local offline reader with `/reader/<token>` links. Remote access to the instance itself
(Tailscale / reverse proxy + built-in login) and an OPDS catalog are separate,
independent features.

- **Zero-knowledge hub**: `shelfgauge hub --data <dir>`, a subcommand of the same binary
  (axum + SQLite + a blob directory, HTTPS through a reverse proxy). It stores only
  ciphertext and never gets a key. Self-hosted first; the protocol is ready for a public
  hub, which is decided later.
- **Roles**: the *instance* (local shelfgauge, owns the library and `userdata.sqlite`),
  the *hub*, and *devices* (browsers running the hub's reader app). Several instances may
  share one account; books are matched by content key. A shelf item's `instance` is the
  mark of the library that put it there (its hub id, `shelf_mark`; how it knows its own
  book files put back on the shelf); the Bookshelf names a book's library as it is now
  (`[hub] instance_name`, else `@handle`).
- **Accounts are anonymous** (no email). Authentication and encryption are separate:
  a revocable *device token* authorizes API calls and binds them to the account; the
  *account key* (32 bytes, only on clients: `userdata.sqlite`, never `config.toml`;
  IndexedDB on devices) encrypts the shelf and user-data records; a *book key* per
  publication encrypts its blobs. A *recovery code* (account id + account key + a
  recovery secret, whose hash is all the hub keeps) restores access; without it and
  without any paired client the hub data is lost (the books are not). (0.21.0: accounts
  per library with an address and a password; no recovery code — a forgotten password
  is reset by the library's admin.)
- **Pairing**: the instance shows a QR code
  `https://<hub>/pair#<pairing secret>.<account key>`; the fragment never reaches the server, the reader app sends only the one-time
  secret and gets a device token. Device list with revocation in the instance's UI.
- **Personal links**: "Open on phone" on the book card publishes the book and shows a QR
  code for `https://<hub>/r/<publication-id>`. The link carries no key and opens only on
  devices paired with the account (the book key comes from the shelf record; since
  0.21.0 on every member's device of the library, through the library key). This keeps
  the hub from becoming a file-sharing service and keeps purchased books with their
  watermarks on the buyer's devices. DRM-protected books are never published (they
  cannot be read at all, see below).
- **Publication = structured data, never HTML** (format built in 0.17.0, see
  "Publication format"): an encrypted manifest, one blob per part (the part's
  `BookContent` blocks) and one per image (whitelisted types, shown through `blob:`
  URLs). Each blob is compressed, padded to the next size of a geometric sequence with
  ratio 9/8 (hides the size fingerprint of well-known books) and encrypted with
  AES-256-GCM (random nonce; associated data = format version + publication id + blob
  path). Block ids do not depend on the split, so annotations made on a device anchor
  exactly like local ones; a changed book is a new publication.
- **Rendering on the device runs the same Rust code in WASM** (`render` and
  `annotations::text`): blob data is untrusted, so trusted code turns it into escaped
  HTML exactly as the server does, under a strict CSP (
  `script-src 'self' 'wasm-unsafe-eval'`, no inline code). That code is the core crate `shelfgauge-core`
  (see "Crates"), built for the device with `wasm-bindgen --target web` (no Node). The reader app is plain
  JS + WASM, reusing `reader.css`/`theme.js`.
- **Sync**: the hub keeps per-account records `(id, kind, seq, ciphertext)` of kinds
  `shelf_item`, `annotation` (id = annotation UUID) and `position` (id = HMAC(account
  key, content key)); clients pull since a `seq` cursor and merge: annotations
  accumulate, the newest `updated_at` wins per id, deletions are tombstones; positions:
  last write wins. Only books on the shelf are synced: publishing pushes their existing
  data, unpublishing deletes the publication and its records on the hub (local data
  stays). Records for books an instance does not have are kept as orphans (annotation
  rules above). Devices work offline (Service Worker + Cache Storage, changes queued in
  IndexedDB).
- **Book files (`.sgbook`)**, agreed 2026-10-15: a second delivery channel for the same
  publication (the hub's publication storage stays). A zip without compression: first
  entry `mimetype` (`application/vnd.shelfgauge.book`, so files are recognized by
  content, not name), then `sg.json` (format version, publication id, account id and
  key id, the book key encrypted with the account key, optionally an encrypted snapshot
  of the book's annotations) and the blobs at the hub's paths. Passed on by any means
  and opened only in the hub's reader app, which copies it into browser storage
  (IndexedDB); it opens only where the account key is, also offline — a forwarded file
  is useless to others. Opening: File Handling API on desktop Chromium, Web Share Target
  on Chrome for Android, an "Open file" button everywhere (the only way on iOS / Safari
  and Firefox). Exporting or opening a file puts the book on the shelf; files do not
  expire and cannot be revoked; the key id in the file is checked (a keyring for old
  keys comes with key rotation). Built in 0.19.0, see "Book files" below.
- **Lifetime and quotas** are hub settings: `publication_expiry_days` (days without
  opens, `0` = never, the self-hosted default; the shelf item stays and the book can be
  republished) and per-account limits on bytes, publications and devices (unlimited by
  default on a self-hosted hub).
- **Abuse and compatibility**: uploads only from registered accounts, rate limits,
  takedown by publication id (`shelfgauge hub takedown <id>`; the operator cannot see
  content but can delete it). The manifest format is versioned; `/api/info` advertises
  the supported range and an instance refuses to publish a format the hub cannot read.
- **Known limits**: web end-to-end encryption protects against a leaked hub database,
  not against a malicious operator serving a key-stealing reader (mitigation: open
  source, self-hosting); a revoked device keeps the account key until the key is rotated
  (re-encrypting all records on a trusted client); copies already cached on a device
  cannot be retracted, nor can exported `.sgbook` files.

### Libraries and accounts (0.21.0)

Phase 30 (decisions in `.debug/docs/sg-v2devplan.md`, Phase 30) replaced the anonymous
per-profile accounts of 0.18–0.20, their recovery codes and the pairing of every
profile's devices. The sections below describe 0.18–0.20 where this one does not say
otherwise.

- **Model**: a *library* on the hub (handle, public id, one *library token*,
  publications, quotas over its blobs and all its accounts' records); an *account* is
  one person in one library, addressed `name.handle` (since 0.26, V3; `name@handle`
  before), role `owner` (the owner profile)
  or `reader` (every other profile, other admins too); a *device* is one browser
  signed in to one account (at most `[quotas] max_devices`, default 5; the library
  token is no device). A person in several libraries has one account in each, not
  linked by the hub. The library token publishes, creates invites, lists, signs out
  and deletes the library's accounts, changes the handle and syncs any of its accounts
  (`X-Shelfgauge-Account` names the account; the hub checks it is the library's).
  Only the library publishes; member accounts read.
- **Addresses** (`shelfgauge_core::address`): name and handle are 3–32 of ASCII
  `a–z 0–9 . _ -`, first and last a letter or digit, stored in lower case; the name is
  unique in its library, the handle on the hub; both are chosen for good (V3 Phase 54, below). Display names (any script) live in the sealed `profile` record.
- **Passwords** (`shelfgauge_core::password`, also in the WASM module): NFKC, Argon2id
  with a random 16-byte salt per account (default and built-in minimum m = 19 MiB,
  t = 2, p = 1; `[passwords]` in `hub.toml` may raise them, never lower; the reader
  refuses weaker parameters from a hub), HKDF-SHA256 splits the output into a *login
  key* (the hub keeps its SHA-256, compared in constant time) and a *wrapping key*
  (seals the *bundle*: the account key). The password and both keys never leave the
  browser (the owner's optional password is derived on the library's computer, which
  holds that account key anyway). `POST /api/prelogin` returns salt and parameters;
  an unknown address gets a stable fake salt (HMAC of the hub's secret and the
  address). Wrong logins slow down per address and per client address
  (`LoginLimiter`: a growing delay, never a lock; signed-in devices are never
  affected). Changing the password, the name, removing another device and leaving ask
  the current password (the hub checks its login key); signing out this device asks
  nothing.
- **Keys**: one random *library key* per library, in generations (`key_id`). Book keys
  are sealed under it in the manifest's plaintext header (`KeyHeader`, publication
  format 2), so every member's device opens every book link and book file of the
  library. Members get the library key as `library_key` records sealed under their
  account key (the library holds every account key and pushes new generations
  itself); annotations, positions and the shelf stay sealed under the account key.
  **Change library key** makes a new generation for new publications; old books keep
  theirs.
- **Invites** (`<hub>/invite#<secret>.<one-time key>`): Settings → Profiles → **Invite
  someone** (a new `hub_only` profile, role `reader`), **Reset hub password** (the existing
  account keeps its address, shelf and notes) or **Invite again** (the account left or
  expired). The library stores with the invite the account key, the current library key
  generation, the library's name and the name the admin gave, sealed under the one-time
  key; the hub deletes the payload when the invite is spent or expires
  (`member_invite_max_days`). `POST /api/invites/preview` shows `@handle` and the kind
  without spending; `redeem` creates the account (or sets the new password) and the
  device. The fragment never reaches the hub.
- **The owner's phone** pairs as before: the QR code of **Read on phone** (or
  **Pair a new phone with this book**, `/r/<id>#pair=<secret>.<account key>`) adds a
  device to the `owner` account; the library never adds a device to another account.
  The owner manages its devices, name and optional password on the computer
  (`/api/library/owner/*`).
- **Removing a member** deletes the profile and the account on the hub (queued in
  `hub_removals` while the hub is unreachable). A removed, left or expired account and
  a deleted library answer every device with a plain `401`; the hub reader then drops
  that account's shelf, copies and keys. `[libraries] expiry_days` deletes an account
  none of whose own devices was seen (the library token does not count; the `owner`
  account lives while the token is seen) and a library none of whose token and devices
  was seen.
- **Older hubs** (since 0.26, V3; V3 concept, decision 12): no hub data of 0.25 or
  older is kept. The hub's schema starts a new series marked by
  `PRAGMA application_id` `SGH3`; a database with data and another id is refused
  (`HubError::OtherDatabase`: start with an empty data directory). `userdata.sqlite`
  v12 empties the library's hub tables (books, profiles, marks and the Showcase's
  folders stay), so a library registers again and invites its members again. 0.21's
  `hub migrate`, the last pull of 0.18–0.20 accounts and the reader's deletion of the
  0.18–0.20 browser state are gone.
- **Addresses** (since 0.26, `shelfgauge_core::address`, V3 concept 3.1): `@`
  separates the hub, a dot the person from the library: `smiths@hub`, `olga.smiths@hub`,
  `*.smiths@hub`; names and handles have no dot. One's own address and anything passed
  on are shown in full; the short form on one's own hub is a handle with a leading `@`
  (`@olga.smiths`, `Address::display_from`), always with the `@` wherever the interface
  shows it (the library's `@smiths` instead of a missing name, "from @smiths" on the
  Bookshelf, the Hub page); the end of a full address (`.smiths@hub`) and a handle to
  type stay bare; typing is forgiving (`olga.smiths`,
  `@olga.smiths`, the full form; `Here`); a single label is always a library, a person
  is always written with the library, in one's own library too (Phase 53.1); a hub's
  name is
  checked in the core (DNS labels, an optional port, no trailing dot, no IDN). The
  hub's sign-in takes only `name.handle` (`parse_sign_in`); the reader also accepts
  `name.handle@<its own hub>` (WASM `normalizeSignIn`).
- **Protocol** (since 0.26): `GET /api/info` names `protocol { min, max }` (V3 = 3,
  `hub::PROTOCOL`); a library refuses a hub whose range lacks its protocol or that
  names none (a V2 hub) before registering, and its watcher waits instead of holding
  calls; the hub reader says "reload" when the hub left its protocol behind. A new hub
  keeps `min` for at least one release after a change.
- **Limits as settings and the operator's tools** (since 0.26, V3 Phase 41, concept
  3.6 and S27): every policy or capacity number is a `hub.toml` key
  (`[libraries] max_members` ≤ 64, `[limits] max_held_calls`,
  `max_held_calls_per_token`, `[operator] terms_version`, `[watch]`); what a format or
  the protocol depends on stays a constant (`hub::fixed_limits`). Unknown keys and
  contradicting caps are refused (`HubConfig::validate`), risky values warned about
  (`warnings`). `Hub.config` is an `RwLock<Arc<HubConfig>>`: SIGHUP
  (`shelfgauge hub reload`, `systemctl reload`) rereads the file and the terms,
  keeps `config::RESTART_ONLY` (`[server]`, `max_blob_bytes`), and resizes the rate
  limiters and the held-call caps in place. A serving hub holds a lock on `hub.lock` and writes its pid to `hub.pid` (a lock on Windows would keep others from reading the pid). The CLI
  works on the database directly and the hub reads states per request: hub database
  V2 adds `operator_log` (append-only by triggers), `hub_status` (one row the hub
  writes every minute: start, version, the hash of the `hub.toml` it read, in-memory
  counters of held calls and of refusals by code, `hub::operator::Refusals`),
  `library_notices` (the operator's actions on a library or its accounts with the
  reason, newest 50, `GET /api/library/state` for the library's token only) and
  `hub_notice` (`hub notice`, in `/api/info` as `notice`, cached a minute). A
  suspended library or account (`libraries.state`, `accounts.state`) authenticates
  with `read_only` (`store::Authenticated`): `require_token` refuses everything but
  `GET` and the device and password routes of `READ_ONLY_CHANGES` with
  `403 suspended`, the library token's push to a suspended account too, and a pending
  invite of someone new; `GET /api/account` names `suspended` (`library`,
  `account`). `delete-library` and `hub account … delete` need a suspension first or
  `--now`. With `[watch] status_file` the hub also writes its warnings to a file for
  `shelfgauge-hub-watch`.
- **What the hub sees, Phase 41 additions:** the operator's own log (actions by
  internal number, with the reasons the operator wrote), the notices kept for each
  library (what was done to it, with the reason; an account by its public id), the
  counts of refused requests per kind (in memory and in the status row, aggregated per
  hub, never per person). Reasons and notices never go to the journal.
- **The personal key** (since 0.26, V3 Phase 42, concept 3.2, S1, S6): the account
  key stays the library's channel to the member (`library_key`, `profile`, requests,
  and the books it puts on the shelf as `delivery` records); a person's annotations,
  positions (with the finished mark) and own shelf entries (books opened from a link
  or a book file) are *personal records*, sealed under a generation of the personal
  key that only the person's devices hold (`shelfgauge_core::keys`): hub kind `p`,
  id = HMAC(personal key, `"p"` ‖ inner kind ‖ 0 ‖ inner id) (the library cannot
  compute it), record version 2 `[2][key_id u32][nonce][ct]`, the plaintext
  `kind ‖ 0 ‖ id ‖ 0 ‖ JSON` padded with the publication buckets. A device takes a
  delivered book off the shelf with a `shelf_release` (account key); the library takes
  it down and deletes both. The hub enforces the writers (`api::may_write`): `p` only
  by the account's devices (the library's token for the owner, whose computer is one
  of the owner's devices), `delivery` and `library_key` only by the library, a release
  and the profile only by devices. The **bundle** (format 2) is a list of key slots
  (`KeySlots`: the account key, the personal key's generations, kinds of later
  builds kept) sealed under the password's wrapping key; writes name `bundle_rev`
  (`409 bundle_changed`). The device that redeems a new person's invite makes
  generation 1; a reset link's password seals the account key alone (S3: the personal
  key only under a password set on a device that holds it; Phase 43 brings the new
  password on such a device). The reader keeps every slot as non-extractable
  CryptoKeys and the raw slot list sealed under a non-extractable device key
  (`ring`), opened only for a password change and **Add a device**. **Pairings** carry
  a payload: the slots sealed under a one-time key that only the link's fragment
  holds (`/pair#<secret>.<one-time key>`, also the owner's from the library); any
  device of an account makes one after the hub checked its password (not while
  suspended); the QR code is made in the browser (`shelfgauge_core::qr` through WASM).
  The library holds only its owner's personal key (`hub_accounts.personal_key`,
  userdata v14) and pushes and pulls only the owner's marks (the outbox triggers are
  the owner's); a member's personal records are kept as pulled, sealed, in
  `backup.sqlite` (`hub_client::backup`, attached to the userdata connection), put
  back by `shelfgauge profiles restore-backup` through `POST
  /api/library/accounts/{id}/restore`, which the hub accepts only while no personal
  record came after the restore's last batch (`accounts.restore_seq`). Book files are
  container 3: the snapshot is the `delivery` and, from the owner's or a device's
  export, the personal records.
- **What the hub sees, Phase 42 additions:** of personal records only their number,
  padded sizes, times, generation numbers and which device token wrote them, never
  their kind, book or content; a `shelf_release`'s time (as before the shelf item's
  deletion); the sealed pairing payloads for their 10 minutes. The library sees the
  same of its members in its backup, and only its own deliveries and the members'
  releases and requests in clear.
- **Recovery and the account's end** (since 0.26, V3 Phase 43, concept 3.2, S2–S5,
  S16, S20): the **recovery code** (`shelfgauge_core::recovery`) is 26 characters of
  Crockford base32 (130 bits; parsing forgives case, spaces, dashes, `O`/`I`/`L`);
  HKDF-SHA256 of it (no salt, no stretching: it is random) gives the recovery login
  (the hub keeps its SHA-256 in `accounts.recovery_hash`) and the recovery wrapping
  key, which seals the key slots as the hub's copy (`accounts.recovery`, kind
  `recovery`, written compare-and-swap on `recovery_rev` with `PUT /api/recovery`, the
  current password asked). It is apart from the bundle, so a reset keeps it. The first
  device of a new person makes it and shows it once; **New recovery code** replaces
  it. `POST /api/recover/open` gives the copy to the right login, `POST /api/recover`
  sets a new password made on that page and adds the device (`password_changed_via =
  recovery`); an unknown address, an account without a code and a wrong code answer
  alike, rate limited as sign-in. **Trust the code to the library** writes the code
  under the account key as `recovery_code` (devices write, the library reads,
  `hub_accounts.recovery_code`, userdata v15); **Reset hub password** puts it into the
  invite payload and the redeeming device opens the copy with it. After a reset a
  device made before it may write the bundle with its token alone, once
  (`POST /api/password/after-reset`, S3); the reset link's own device may not. Every
  bundle write names its personal key generations (`accounts.bundle_generations`, in
  clear, as is the copy's), so a device holding a generation the bundle lacks offers
  **Keep older notes** (its password reseals the bundle; the device takes the bundle's
  generations too). A device reads every generation it holds and moves older records
  to the newest (`store.moveOlder`: sealed again, the old hub id deleted); **Start my
  notes anew** makes generation max + 1 under a new password set there; **Forget old
  data** deletes the records of generations it does not hold. **Export personal data**
  (`shelfgauge_core::personal_export`, `shelfgauge-personal-export` version 1: the
  record plaintexts with their kinds; inner ids are the annotation's id or the book's
  content key, the same in every account) and **Import** (merged, newest wins) are
  made on the device (WASM `writeExport`/`readExport`). **The admin's delete** of a
  member sets `accounts.delete_at` (`[libraries] deletion_delay_days`, 0 = at once):
  read only until then (`HubError::Deleting`, `deleting`; leaving stays possible),
  `GET /api/account` answers `delete_at`, the daily expiry deletes the due ones,
  `POST /api/library/accounts/{id}/keep` cancels; the library keeps the profile
  (`hub_accounts.delete_at`, `delete_profile`) and deletes it when the account is gone
  from the hub's list, and sends no new library key meanwhile. The account list also
  answers `active_at`, `expires_at` and `expiry_warning_at` (`expiry_warning_days`).
- **What the hub sees, Phase 43 additions:** whether an account has a recovery code,
  the copy's sealed bytes and size, the generation numbers of the bundle and of the
  copy, when the code was used (`recovery` as the password change), failed attempts
  (counted, never logged with an address), a pending deletion's date. The library sees
  a member's recovery code only if they trusted it to it. Never logged: the code, its
  login and wrapping key, the copy, exports.
- **The library's recovery code** (since 0.28, V3 Phase 48.1, concept 3.7, decision 18,
  S36): the library's own code, of a person's form (`RecoveryCode`) but apart from the
  owner's personal one. HKDF-SHA256 of it with the infos of `hub_client::vault`
  (`LOGIN_INFO`, `VAULT_INFO`; no salt: a library being restored knows only its
  handle) gives the recovery login (the hub keeps its SHA-256 in
  `library_vaults.recovery_hash`, hub schema V17) and the vault key, which the library
  keeps (`hub_vault`, userdata v25), never the code. **The vault** is JSON
  (`shelfgauge-library-vault` version 1, with the userdata schema version) of the rows
  of `vault::PARTS`: the profiles of the accounts on the hub (no PIN or password),
  `hub_library` without its token, the library key generations, the key pairs' seeds,
  the card's text, each account's id and key (never the owner's personal key, a
  trusted `recovery_code` or a sync cursor), the shelves, the lent copies, the audience
  keys, the grants with their keys and tokens, the Showcase and audience folders and
  the sharing settings. It is sealed under the vault key (kind `library_vault`) and
  kept on the hub, compressed, with `PUT /api/library/vault` (library token, compare-and-swap on
  `rev`, at most `[libraries] max_vault_bytes`; the recovery login with the first
  vault and with **New library recovery code**, which also ends a restore started with
  the old code). Each round's `refresh` reads `GET /api/library/vault` and uploads the
  vault only when the SHA-256 of its rows changed; a refused upload is logged as a
  warning and kept (`hub_vault.error`), and Settings → Hub says the vault on the hub
  is behind while what a round would upload differs from what it uploaded last. **A restore** goes into a fresh
  library (no hub, no profile but the owner's): `POST /api/library-recovery/start`
  (handle and recovery login; an unknown handle, no vault and a wrong code are all
  `invalid_login`, rate limited per handle and client as sign-in) opens
  `library_recoveries` with `ready_at` `[libraries] recovery_delay_hours` (72) ahead (a
  second start keeps it; never finished, it is dropped 30 days after); the running
  library sees it in `GET /api/library/vault`, shows it on every admin page
  (`AppState::library_recovery`) and can cancel it (`DELETE /api/library/recovery`);
  `POST /api/library-recovery/finish` after `ready_at` gives a new token (the old one
  stops working), the public id and the vault; the library keeps that answer in
  `hub_restore` until the rows are written (`vault::restore`, one transaction: the
  columns this build has, the owner profile updated, uploads not finished marked
  expired). The library keeps its id, handle, standing, accounts, grants and keys, so
  readers who pinned them see no change (S35 untouched). The owner's personal key is
  not in the vault: `hub_library.owner_key_missing` stops `owner_personal_key` from
  making a fresh generation 1 beside the real one (and the owner's password from
  being set, and the owner's devices from being paired: such a device would never
  get the key) until **Bring my notes back** opens the owner's own recovery copy
  (`POST /api/recover/open` with the owner's code; its account key must be the
  library's for the owner) or **Start my notes anew** takes one generation above every
  generation of the owner's records kept in the backup (refused until a sync of the
  owner's account succeeded since the restore); both pull the
  owner's account again from the start. A library under restore is not expired.
  Steps are told to the library as notices (`recovery_started`, `recovery_cancelled`,
  `recovered`), not written to the operator log. The hub sees whether a library has a
  vault, its size, revision and times, and when a restore was started, cancelled or
  finished. Never logged: the code, its keys, the vault. The command line does the
  same (`shelfgauge recovery code|status|cancel|restore|forget`, `main.rs`; the
  code is asked without echo or read from standard input, never an argument): the
  restore steps are `vault::start_restore` and `vault::finish_restore`, shared with
  Settings → Hub; `recovery restore HUB HANDLE PATH` makes a library in PATH, writes
  the hub's address into its config.toml, and finishes a waiting restore when run
  again.
- **Registration and probation** (since 0.26, V3 Phase 44, concept 3.5, decision 15,
  S12, S17): `[libraries] registration` is `invite`, `open` or `closed` (checked before
  an invite code is spent). With open registration `GET /api/libraries/challenge`
  gives a stateless challenge (`hub::registration`: version, time, bits, 16 random
  bytes and a 16-byte HMAC-SHA256 tag under a key derived from `hub_secret`; 5
  minutes); `POST /api/libraries` takes `challenge` and 16 `nonces`, each making
  `SHA-256(challenge ‖ i ‖ nonce_i)` start with the challenge's bits
  (`shelfgauge_core::pow`); a spent challenge's hash is kept until it expires
  (`spent_challenges`), in the creation's transaction, so a refused creation spends
  none. The bits are `registration_pow`, +1 at half of `new_libraries_per_hour` in the
  last hour, +2 at three quarters; at the limit, or during the operator's pause
  (`registration_pause`), `503 registration_paused` with `Retry-After`. The pace is
  counted in `registrations` (every creation, deleted libraries included, a day
  kept). `denied_networks` refuses a client's address by CIDR. A new library keeps
  `reg_network` (its client's /24 or /64) and is in probation until
  `coalesce(probation_until, created_at + probation_days)`, never with `probation_days =
  0` (`store::probation_end_sql`, the one rule for all of it): `effective_quotas` caps
  its bytes at `probation_max_bytes`, `create_member_invite` its accounts at
  `probation_max_members` and its new-member invites per UTC day
  (`invites_day`/`invites_count`; `probation_invites_per_day`, then `invites_per_day`;
  `429 invite_limit`). The first use (`first_used_at`) is set by `insert_device`
  (every sign-in, invite, pairing and recovery) and a library's first publication;
  the daily sweep (`Hub::expire`) deletes libraries without one after
  `unused_library_days`, erases `reg_network` after probation, establishes
  (`established_at`) the used libraries out of probation online on
  `established_active_days` UTC days (`active_days`/`last_active_day`, counted by the
  library's own token in `authenticate`), and frees held addresses (below). A real change of the handle (`store::set_handle`, not to the
  same one) sets `active_days` to 0 and `last_active_day` to NULL (Phase 44.1,
  decision 7): being established costs its days online after the handle was chosen, so a
  library kept online under a throwaway handle cannot take a wanted one the day before
  it is established. **Permanent addresses** (V3 Phase 54): `store::set_handle` answers
  `409 handle_held` once the library was used or established
  (`Standing::handle_fixed`), and `POST /api/name` and `/api/library/owner/name` always
  `409 name_fixed` (kept for libraries of 0.27). Deleting a library
  (`delete_library_rows`) moves the handle and skeleton of a used one to
  `retired_handles` (no id; `established`, schema V19), freed by the daily sweep after
  `handle_reuse_days` (established) or `name_reuse_days` (only used). Every way a member
  account ends apart from its library goes through `store::end_accounts`, which writes
  its name, public id and the time into `held_names` (deleted with the library) in the
  same transaction; `name_taken` refuses a held name, by exact match. `POST /api/lookup`
  answers `410 gone` for a held handle, a held name and anyone in a retired library, and
  counts it as an unknown answer. Handles are compared by `handle_skeleton` too
  (`libraries.handle_skeleton`, not unique), against live and retired ones; member
  names are not folded. `GET /api/library/state` answers `probation_until`,
  `unused_delete_at`, `first_used`, `handle_held`, `established`, `held_names` (with
  `until`, the newest 100),
  `invites_per_day` and the probation's caps, and since V3 Phase 56.11 `active_days`,
  `established_active_days`, `limits` and `limits_after` (null outside probation), both a
  `store::LibraryLimits` with the library's own quotas: bytes, publications, accounts,
  invites a day, `writes_out`, `takes_requests`. `GET /api/info` has the same two for any
  library (`library_limits`, `new_library_limits`). The hub computes them, the library
  only shows them: on Dashboard → Hub (`dashboard_hub::steps`, `limit_rows`), in the
  registration form and, from the answer kept in memory (`KeptHub::new_until`), as hints
  on the Dashboard, Settings → Hub (who may ask for the catalog) and Settings → Profiles
  (invites). **About this hub** at the end of Dashboard → Hub (`dashboard_hub::about`, V3
  Phase 56.11.1) shows the rest of `/api/info` that concerns an admin: the operator, the
  terms, how long things are kept, the limits of a person and between libraries; never
  the hub's quotas, since the library may have its own. What an older hub does not send is left out. The library solves the challenge on
  every core in the background (`Challenge::solve`, at most 26 bits) while the page
  refreshes itself (`Registering` in `AppState`), waits out pauses up to an hour,
  keeps `hub_library.unused_delete_at` (userdata v16) and, when its token is refused
  after that date, clears its hub data (`forget_unused_library`, the message from
  `hub_removed_unused`) and never registers again by itself.
- **What the hub sees, Phase 44 additions:** the client network of a registration (a
  /24 or /64, during probation only), when each library was created (a day of
  `registrations`, deleted ones included), the hashes of spent challenges for 5
  minutes, the deny list and the pause with the operator's reasons, a library's
  first use, days online (a count and the last day), when it was established,
  and the retired handles with their day. Since Phase 54 also the names and public ids of
  deleted accounts, until the hold ends. Never logged: challenges, nonces, networks,
  handles.
- **What the hub sees, Phase 45 additions:** one more write of the library into a
  member's account when it takes requests up (`seen`, right after the pending check
  that woke it), and catalog index uploads when the library's contact window changes
  (at most once per full round); never the window itself, which is inside the sealed
  index (see "Receipts, the contact window, one session" under the library's
  catalog). Never logged: the window, the presence history.
- **Library keys, the card and address lookup (V3 Phase 48, for 0.27.0;
  `shelfgauge_core::card`, `hub::library_keys`, `hub_client::library_keys`,
  `assets/hub/lookup.js`):** a library makes three key pairs per generation (seal,
  mail, signing; `userdata.sqlite` v18 `hub_library_keypairs`, retired ones kept
  the hub's `access_request_days` for requests in flight, and longer while the hub does
  not say how long that is) and publishes their public halves as one key set
  (`GET|PUT /api/library/keys`, by its token; the first set is trusted on the token).
  A later set is taken only with a key change signed by the current signing key and
  bound to the library's id and the hub (`[version 1]` followed by sorted compact JSON,
  label `key_change`); the library never replaces its keys unsigned (S35): a library
  that lost them asks the operator, whose `hub library <n> reset-keys --reason` drops
  keys and card and raises a floor below which no first set is taken. **The card**
  (`PUT /api/library/card`, label `card`) is the library's name, description and
  languages, signed and bound to its id, hub, handle and key generation; the hub
  checks it against the keys and its policy (closed mode only, no window or break, no
  rules, no unknown fields; `[lookup] max_card_bytes`) and drops it when the handle or
  the keys change. **Lookup** (`POST /api/lookup`, a signed-in device only, S34) takes
  a handle, never a person's address or another hub's, and answers the key set, the
  card and the key changes since the asker's pinned generation; an unknown or
  suspended library is `404 no_such_address`. `[lookup] per_hour` limits an account's
  look-ups and `unknown_per_day` its unknown answers, after which every look-up of the
  account is refused (a 429 tells nothing). **The reader** opens `/to#<address>` (the
  address in the fragment never reaches the hub; a static page) and **Find a library**
  from Explore (the last item of its library switch; the `/to` page shows the Explore
  tab lit); `judgeLookup` (WASM, `shelfgauge_core::card::judge`) checks card
  and chain against the pin the person keeps (a personal record `pin` by the
  library's id, under the personal key, Export and Import included): a new pin, the
  same keys, a signed change (a quiet line), or a warning with Continue and Cancel
  (an unsigned change, or another library under the address). The card shows the
  address next to the name (S18). Interop vectors in `tests/fixtures/card/`.
- **What the hub sees, Phase 48 additions:** which account looked up which library
  and when (the rate limits count by account, in memory), the libraries' public keys,
  key changes and cards (public by design). Never logged: looked-up addresses and
  handles, keys, fingerprints, card text; a look-up logs only the found library's
  internal number at debug level.
- **The library's mailbox, the sender stamp, tokens (V3 Phase 49, for 0.27.0;
  `shelfgauge_core::mailbox`, `hub::mailbox`, `hub_client::mailbox`):** the hub's
  plumbing for what crosses between a person and another library. **The mailbox**
  (hub schema V7 `mailbox`) holds records a signed-in device writes to another
  library (`POST /api/mailbox`; never the library's own token, never one's own
  library: members ask through their account); kinds: `access_request` only for now.
  The hub **stamps** the record with the device's account (the body has no sender
  field) and keeps one record per `(library, record id)`: a resend writes nothing
  twice. The record is sealed to the library's current seal key (HPKE Base mode,
  label `access_request`) with the context `library id ‖ sender account id ‖ record
  id`, so a record copied under another account, id or library does not open: the
  library opens with the context built from the hub's stamp. The hub refuses an
  unknown or suspended library (`no_such_address`), one without keys (`no_keys`), a
  record not sealed to its current generation (`stale_keys`), a sender whose library
  is in probation (`probation`) or that the library blocked (`blocked`), a second
  open access request of a sender to a library (`request_open`), a full mailbox
  (`mailbox_full`) and more new requests per sender and day than `[lending]
  access_requests_per_day`. A record lives `access_request_days`; the library pulls
  its mailbox by sequence number (`GET /api/library/mailbox`, the sender as account
  and library public ids and the address at the pull), deletes what it handled, the
  sender withdraws its own; both leave tombstones, swept daily with expired records.
  The mailbox's sequence number is part of the library's held pending check, so a
  write wakes it. Mailbox bytes count in the hub's total and the mailbox cap, not in
  the library's quota. **Reply tokens** (32 random bytes made by the requester's
  device, the hub keeping their SHA-256, given with a request, expiring with it,
  revoked by the account or by withdrawing; the registered hash is the SHA-256 of the
  bearer text exactly as sent) let the library they were given to write `inbox`
  records into the requester's account (`POST /api/reply`, `/api/reply/delete`, the
  token as bearer, `reply_writes_per_day` and `reply_records` per token, in the
  requester's library's quota; refused while that library or the account is
  suspended); the stored id is an HMAC of the token's hash and the
  writer's id under the hub's secret, so writers never overwrite each other and the
  home library cannot group them by lender; what a reply is (grant, receipt, …) is
  sealed inside (Phase 50); the account's devices delete `inbox` records, the library
  never writes them and its merge and backup ignore them. **Read tokens** are
  registered and deleted by their library (`PUT|DELETE
  /api/library/read-tokens/{hash}`, at most `max_grants`); nothing is read through
  them before the audience catalog (Phase 51). **Blocks** (`PUT|DELETE|GET
  /api/library/blocks`, by the account's public id, at most `max_blocks`; a pattern
  column kept empty, S9): a block turns the account's open records into tombstones
  and refuses its next write. **The library** (`userdata.sqlite` v19 `hub_mailbox`,
  `hub_library.mailbox_seq`) pulls its mailbox in its session after its own
  accounts' requests, opens each record with the generation it names (a retired
  generation is kept as long as the hub's `access_request_days`, published in
  `/api/info` under `lending`), keeps what opened until handled, withdrawn or
  expired, and deletes on the hub what does not open. Phase 50 shows them and gates
  the mailbox with the card's mode. Interop vector in `tests/fixtures/mailbox/`.
- **What the hub sees, Phase 49 additions:** which account writes to which library's
  mailbox and when, the records' sizes (never their content); which library a reply
  token was given to and when it writes, sizes and times of `inbox` records; how many
  read tokens a library has; whom a library blocks, by account id (S13). The home
  library of a requester sees that `inbox` records come and go in the account
  (count, size, time), never from which library or what they are. Never logged:
  tokens and their hashes, record ids, senders' addresses; a mailbox write names no
  target library (the request span names the sender's account; both together would
  be the graph of who writes to whom), the library's pull logs its number and counts.
- **Access to a catalog: requests, approvals, grants (V3 Phase 50, for 0.27.0;
  `shelfgauge_core::access`, `hub_client::access`, `web::routes::readers`,
  `assets/hub/access.js`):** a person asks another library for its catalog and its
  admin decides. **The card's mode** is `closed` (the default) or `on_request`
  (Settings → Hub, *Who may ask for the catalog*; signed in the card, the hub keeps it
  in `library_cards.mode`, schema V8); *Automatic* (V3 Phase 56.4, S9 relaxed) is
  the library's own and not in the card. The hub takes
  an `access_request` only for a library `on_request` and not in probation, else
  `403 closed` (after the key checks, so a library without keys still answers
  `no_keys`). **The request** (`[1]` + JSON, padded to the publication buckets,
  sealed as a Phase 49 mailbox record): a one-time X25519 public key made for this
  request, the reply token's bearer text, the name the person gives (at most 64
  characters) and an optional message (300). The person's device keeps the request
  as a personal record `access` per library (under the personal key, so the home
  library reads none of it: the one-time seed until the answer, the reply token, the
  grant), written before it is sent: a resend uses the same record id. **The
  answer** (`granted` or `declined`, with the time) is HPKE-sealed to the one-time key
  (label `grant`, the mailbox context of library, requester and request id) and
  written as an `inbox` record with the reply token; **a grant** in it carries a grant
  key (32 random bytes), the read token's bearer text, and fields kept for later
  (`audience`, `rules`; a `pattern` is refused). **Later messages** under the grant
  key (`[2]` ‖ nonce ‖ AES-256-GCM, AD `sg-grant` ‖ version ‖ library ‖ requester,
  numbered `n`; for now `removed`) go the same way. The reader takes `inbox` records
  after each pull (`access.absorb`): it tries each pending one-time key and each grant
  key, acts only on a higher `n`, deletes what it took and leaves alone what opens
  with no key held here (a later shelfgauge's letter). **The library**
  (`userdata.sqlite` v20: `hub_card.mode`, `hub_mailbox.decision`, `hub_grants`,
  `hub_blocks`, `hub_answered`, `hub_library.reconciled_at`) lists the requests on
  **Dashboard → Readers from other libraries** (`/dashboard/readers`; the name next to the address the hub
  stamped, the message as text) with **Allow**, **Decline** and **Block** (Block
  answers `declined` and blocks the account on the hub); people with access with
  **Remove access** (a `removed` message, the read token deleted, the reply token
  released); blocked accounts with **Unblock**. **Access and books are two rights**
  (V3 Phase 56.4, v30): `hub_grants.origin` says who gave the access (`manual`,
  `trusted`, `automatic`) and `books` whether the person may
  ask for books; without it `sharing::plan` answers a book request `not-allowed` (the reader says so
  and offers Ask again), until
  **Allow books**, which is local and works at once. `hub_removed` remembers accounts
  whose access was removed or whose request was declined or blocked, until an Allow is
  carried out: their next request waits for an admin. **Trusted libraries**
  (`hub_trusted`, by public id, so a later holder of the handle inherits nothing; level
  `catalog` or `books`): `access::screen`, at the start of `carry_out`, looks at each
  request once (`hub_mailbox.origin` is empty until then) and records an `allow` with
  the origin `trusted`, unless the person is in `hub_removed` or the library has
  `hub_card.trusted_cap` (50) such grants. **The Automatic mode** (`access::automatic`:
  `hub_card.automatic_since` with the mode `on_request`, so the card and the hub see no
  difference) does the same for everyone else with the origin `automatic`, the catalog
  only, up to `others_cap` (200) in all. Both caps are set with the mode on Settings →
  Hub, up to the hub's `max_grants` (in `/api/info`); the rest are left to an admin, also when
  their library is trusted later. A new request never lowers what a person has.
  **Trust** stands beside a request (which it allows too) and beside a person with
  access; a library is also trusted by its address before anyone asked: the library
  reads the address itself and asks the hub (`POST /api/library/lookup`, the library's
  token, S34 relaxed) for the handle, which answers the public id and the handle, never
  a person, the keys or the card, with the `[lookup]` limits counted per library; the list changes the level and ends the trust, for the access already given
  only when ticked. An Allow the hub refuses for its `max_grants` goes back to the
  admin undecided and the round goes on. A click records the decision; the
  library's next round carries it out (`access::carry_out`, every tick when there is
  work or a mailbox record opened). A request whose one-time key was answered before
  (`hub_answered`, kept `ANSWERED_KEEP_DAYS`) or that is not a readable request is
  deleted unanswered. **Reconciliation** (after work, else every 6 hours): the hub's
  lists of reply tokens given to the library (`GET /api/library/reply-tokens`) and of
  its read tokens are compared with `hub_grants` (the token list read before the
  mailbox is pulled, so a request not yet pulled keeps its token): unknown reply
  tokens are released (`POST /api/library/reply-tokens/release`), unknown read tokens
  deleted, a grant whose reply token is gone (revoked by the person: *Leave*) ends,
  and kept tokens are renewed within 30 days of their end (`POST
  /api/library/reply-tokens/keep`, to `[lending] grant_reply_days`, 365). Grants are
  not in the sealed `backup.sqlite`: after a restore the reconciliation releases the
  tokens the library no longer knows, and those people ask again. **The reader**: the
  library's page (`/to#…`) shows *Its catalog*: closed, the form *Ask for the
  catalog* (with what the hub sees), or the request's state with **Cancel the
  request** (`/api/mailbox/withdraw`), **Leave** (`/api/tokens/revoke`), **Ask again**
  and **Forget**; My account lists *Other libraries*. Nothing is read with a grant
  yet (the audience catalog, Phase 51). Interop vector in `tests/fixtures/access/`;
  browser check `.debug/TESTS/access_smoke.mjs`.
- **What the hub sees, Phase 50 additions:** whether a library takes requests (its
  card's mode); that a reply token given to a library is kept for a year or released
  by it, and when; which read tokens a library has registered. The answer and the
  grant are sealed: the hub sees an `inbox` record's size and time and cannot read
  it, but it can infer the outcome: a reply token kept for `grant_reply_days` and a
  read token registered mean a grant, a token released or left to expire a refusal
  (S13-like: hiding it would take fake keeps). The home library still sees only
  `inbox` records coming and going.
  Never logged: tokens and their hashes, names, messages, request ids; a library's
  round logs only the counts of what it carried out.
- **The audience catalog (V3 Phase 51, for 0.27.0; `hub_client::audience`,
  `catalog_sync::sync_audience`, `assets/hub/showcase.js`):** everyone a library gave
  access reads one copy of its catalog for other libraries. **Marks**: a folder is
  shown to other libraries by a second checkbox next to the Showcase's (the sidebar
  and the folder's page, `audience_folders`, the same inheritance as the Showcase's
  marks, but its own table); shown only while the card says *On request* or someone
  has access. **The audience key**: generations from 1 (`hub_audience_keys`, states
  `current`, `sending`, `retired`; at most 4 kept), made with the first grant and
  carried in every grant (`Grant.audience`). **The catalog**: built from the
  audience marks as the members' one, with no publication ids (people of other
  libraries cannot open members' publications), sealed under its own catalog key,
  which the index header carries sealed under the audience key as a record of kind
  `audience_catalog_key` (`key_scope` `audience`); its blobs live under `a/` on the
  hub (`a/index`, `a/c/<n>`, `a/t/<cover>`; the associated data binds the whole path,
  so an `a/` blob never opens as a members' blob or the other way round;
  `catalog::ScopedPath`). It exists only while some grant is allowing or granted:
  without one the library deletes every `a/` blob and forgets its state. Thumbnails
  are uploaded ahead (at most 100 per round), never asked for by outsiders. Its own
  tables (`hub_audience_catalog`, `hub_audience_chunks`, `hub_audience_covers`;
  `userdata.sqlite` v21, with `hub_grants.audience_sent` and
  `hub_library.audience_change`). **Change audience key** (Dashboard → Readers from
  other libraries, suggested after Remove access): a new generation in `sending`
  goes to every grant as a message `audience_key` under the grant key (its counter
  written before it is sent), then becomes `current`, the old one `retired`, and the
  audience catalog is sealed again under it. **The hub**: `GET /api/audience/{*path}`
  with the read token alone (`Bearer`), only `a/` blobs of the token's own library;
  an unknown token `401`, a suspended or deleted library `403`, `[lending]
  reads_per_minute` (120) per token, `429` past it; a member's device token gets
  `404` for `a/` paths on `/api/catalog/`. **The reader**: *Open its catalog* on the
  library's page and in My account leads to Explore with `from=<library id>`; a
  switch at the top leads from the home library to each granted one. The other
  catalog is kept on the device under `x/<library id>/…` with its own floor, read
  with plain `fetch` (a `401` is the access's end, the kept copy is dropped, not a
  sign-out), checked against the pinned library id, the scope and an audience key
  generation the grant holds (else *Waiting for a new key*). Search and cards as at
  home; **Ask for this book** (Phase 52, below); "N new since your last visit"
  from the last visit kept in the device's catalog store only. A `removed` message,
  Leave and Forget drop the kept copy. Interop vector
  `tests/fixtures/catalog/audience.json` and `audience_message` in
  `tests/fixtures/access/access.json`; browser check `.debug/TESTS/access_smoke.mjs`.
- **What the hub sees, Phase 51 additions:** that a library has an audience catalog,
  its blobs' sizes and when they change; which read token fetched which `a/` blob and
  when (so who of the people with access reads the catalog, and how often), not what
  is in it; that an `inbox` record went to each person with access at a key change
  (its size and time). Never logged: read tokens, keys, names, paths beyond the
  library's number.
- **Sharing books with people granted access (V3 Phase 52; `hub_client::sharing`,
  `web::hub_sync::serve_shared`, `routes::shelf::share_copy`,
  `assets/hub/access.js`):** off twice by default: the hub's `[lending] outsiders`
  (`/api/info` says it) and the library's **Share books with people who have access**
  on Settings → Hub (`sharing`, `userdata.sqlite` v22, with
  books per person and day and the days a copy stays, each within the hub's most).
  **The request**: the reader looks the library up again (`lookup.currentKeys`, judged
  against the pin) and writes a `book_request` (`{book, at}`, the audience catalog's
  book id; sealed to the seal key with `SealLabel::BookRequest`, no reply token: the
  answers go through the grant's) into its mailbox, noted in the `access` record's
  `asks`. The hub refuses it with `sharing_off` while it does not share, counts it per
  sender, library and day (`book_requests_per_day`, `429 book_limit`) and as open
  requests, and keeps it `book_request_days`. **The library's round** (after the
  audience keys) plans each request from what it holds now: no granted grant for the
  stamped sender, or answered before (`hub_shared`), deletes it unanswered; then
  **Cannot share** `off` (not shared here or on the hub), `closed` (not in a folder
  shown to other libraries now), `limit` (the person's books of the last 24 h).
  Otherwise a `receipt` `seen`, then the copy: one in `hub_lent` under the current
  audience key generation, with a day left and still in the hub's listing, is given
  again; else a new publication whose manifest header (`key_scope` `audience`) seals
  its book key under the audience key (`audience_book_key`), uploaded with
  `PUT /api/pub/{id}/{blob}?share=<days>`; `drm`, `missing`, `too-large`, `quota` and
  `failed` are answered as such. Then a `lent_book` message (publication, book key,
  content key, title, authors, expiry) and the request is deleted. Every message goes
  through the reply token with its counter written first: the receipt under the
  request's id, the book under `<request>_b` (a device's deletion is unconditional, so
  a late deletion of the receipt it took must not hit the book); the reader matches
  them by request, not by counter. **The hub's copy**: `publications.scope` `audience` and `expires_at`
  (hub schema V10): at most `max_lent_copy_days`, never extended, deleted by the
  expiry whatever its reads; a members' device gets `404` for it, a manifest's header
  scope must match the upload's; `GET /api/lent/{id}/{*blob}` with a read token of the
  same library (`book_reads_per_minute`), counted as `copies_shared` and
  `shared_reads` in the library's day. **The reader**: the book goes on the shelf as a
  personal `shelf_item` of kind `lent` with its book key and `from` (never over the
  person's own library's copy), read from `/api/lent/` with the read token alone
  (`store.lend`; a `401` is the access's end, never a sign-out) and kept by the Service
  Worker as other blobs, so it stays readable after the copy or the access is gone;
  it is never asked for again by itself, and makes no book file. Browser check
  `.debug/TESTS/share_smoke.mjs`; vectors `book_request`, `receipt_message`,
  `lent_message` in `tests/fixtures/access/access.json`.
- **What the hub sees, Phase 52 additions:** that a person asked a library for a book,
  and when (never which book: the request is sealed); that a library uploaded a shared
  copy, its size and expiry, and which read token fetched which of its blobs, and when
  (so who read a shared copy, not what it is). Never logged: request ids, publication
  ids, read tokens, book keys.
- **Mail on one hub (V3 Phase 53; `shelfgauge_core::mail`, `hub::mail`,
  `hub_client::letters`, `routes::letters`, `assets/hub/mail.js`):** letters between
  people of one hub and to a library that takes requests. **Keys**: a person's mail
  key is made from a generation of the personal key (`HMAC-SHA256(personal key,
  "shelfgauge mail seed v1")` → X25519), so every device holding it has it and pairing
  and recovery carry it; the reader puts the public key on the hub
  (`PUT /api/mail/key`, only a higher generation replaces it). A library's mail key is
  one of its key pairs (Phase 48). **The letter**: `[1]` ‖ JSON (`id`, `at`,
  `from.name`, `text`, at most 5 `attachments`, `by_person`, `reply_to`, `quote` (at
  most 500 characters of the letter it answers, only with `reply_to`; Phase 53.2);
  unknown fields and attachment types kept), padded, sealed with HPKE **Auth mode** from the sender's
  mail key to the recipient's current one; the context is sender id ‖ recipient id ‖
  letter id, so a letter put under another sender, recipient or id does not open.
  Readers and libraries keep the text to 6000 characters and 12 000 bytes, and measure
  the whole letter as sealed (`Letter::sealed_len`) against the hub's `max_letter_bytes`
  before keeping or sending it; an automatic letter is cut to fit.
  **Delivery**: `POST /api/mail {to, library, id, generation, from_generation, data}`
  by a device (the recipient by the public id a lookup gave; a person's address is
  looked up like a library's, `POST /api/lookup`). The hub refuses a sealing to
  another generation than the recipient's (`409 stale_keys`) and a sender whose key
  on the hub is another generation (`409 stale_sender_key`, so a device holding an
  old personal key never sends a letter that cannot open); checks who may write, the
  blocks, probation, `[mail]` limits and the recipient's library's quota (books before
  mail); and stores a record of kind `mail` in the recipient's account (its id an HMAC
  of sender and letter id under the hub secret: a resend writes nothing twice) with a
  **stamp** (`mail_stamps`: the sender's kind, public ids, address, key generation and
  key, the hub's time). Only the account's devices get `mail` records and stamps,
  never the library token; devices may only delete them. **Who may write**
  (`accounts.mail_from`): `library` (the own library only, the default) or `contacts`
  (also those in `mail_allow`: the people one wrote to and those allowed by address);
  a block refuses in any mode; both refusals are the same `not_allowed`.
  **The reader** takes `mail` records into personal records `letter`
  (`in:<sender>:<id>` / `out:<to>:<id>`, with the hub's time) and `contact` (by the
  correspondent's public id, up to four pinned keys): a person's first key is trusted
  on first use, a library's is checked against its pin (`lookup.currentKeys`); a key
  that differs holds the letters (`pending`) until **Continue** or their deletion. An
  address that went to another account (V3 Phase 54, `claimAddress`): contacts are kept
  by account, so a look-up or a letter that brings a known address under another account
  id marks the earlier contact `former` and the later one `instead_of`; until
  **Continue** (`acceptHolder`) nothing is sent to it (`AddressTaken` from `find`,
  `write` and `send`: New letter, a group's addresses, Allow letters from, a reply). A
  letter written is kept first (`sending`), then sent; refused, it stays with
  **Send again**. The page `/mail` (the Mail tab with its unread count; Phase 53.2)
  is a shell page of its own, `templates/hub/mail.html`, with the reading view's
  parts (the sidebar with tabs and the list toolbar, the column as `article.reader`,
  the running head, the status line, `partials/reader_settings.html`), so
  `reader.css`, `theme.js` (the reading settings and focus mode, shared with books)
  and `app.js` (the sidebar) work unchanged; `reader.js` is not loaded, and `mail.js`
  runs the tabs (`Direct`, `Groups`, `Saved`, the search results), the list toolbar
  (`syncTools`, `setupPager`: the actions while the tab has something to check, on
  Groups Mark read (on only with something unread checked) and Members; the pager on every tab; Members, or "5 people ›" over
  a group's letters, puts the people of one group (`page.members`, `drawMembers`) in
  place of the list of groups: Invite, Remove (several by one new list) and Rename for
  the starter, Leave for all; the button again, `Esc` or a tab goes back; on Direct
  the same button is People (`page.people`, `peopleKnown`, `drawPeople`): everyone with a
  letter to or from the account, also a deleted one (`contact.last_at`), and the members
  of its groups except those only invited to or declined, made on the device from the
  records it has; a contact only looked up and a `former` holder are left out; its pen
  (`list-write`) begins a New letter to the people checked, several of them a group
  (`beginLetter`; no box on a library or someone blocked); Block and
  Delete of the checked conversations are in ⋯), focus mode,
  the keys (`f`,
  `/`, `w`, `r`, `Esc`; the top bar's pen for New letter and, in a conversation, an
  arrow for Reply; a letter's Reply (every letter sent, one's own too), Star and
  Delete in its ⋯ menu; letters as cards, one's own tinted with the accent, a line
  with the day before each day's first letter; a reply line docked at the bottom of an open conversation,
  as the reader's note panel: one field that grows, Send on its right as a paper
  plane, off while the field is empty, lifted above a phone's keyboard by
  `visualViewport`; its head only while in use, `r` puts the caret in it, in focus
  mode it goes with the top bar; its draft kept per conversation; Reply from a
  letter's menu answers it (`reply_to`) and quotes the words selected in it or its
  first paragraph (`quote`, removable), shown above the reply's text as a link to
  that letter; a reply typed straight in has neither; over the line a round button
  (`setupJump`) to the end of the letters the column is scrolled towards, shown while
  that end is more than a screen away and gone after a pause) and the Aa panel (plus the
  order of letters, oldest first unless Newest first is chosen,
  `shelfgauge-mail-order`): the theme is the whole app's, the text settings (font,
  size, line spacing, width, alignment, the status line) and focus mode are Mail's
  own (`data-own-settings` on the page; theme.js keeps them under
  `shelfgauge-mail-text` and `shelfgauge-mail-text-focus`, at first as the shared
  ones with the alignment Left). Letters are opened once per page load and kept in memory;
  the search runs over them on the device (words in any order, case and accents
  ignored). A **star** is a personal record `star` (`{id, starred, updated_at}`, keyed
  by the letter's record id), not a field of the letter, so a star and a read mark
  from two devices never overwrite each other. My account → Mail settings.
  **Groups** (Phase 53.1; `shelfgauge_core::group`): letters to several people of one
  hub, not an object on the hub. A letter carries `group {id, version, mark, secret,
  list}` inside its sealing: `mark` one of `invite`, `joined`, `declined`, `list`,
  `left`, `removed`; the secret (32 bytes) only in an invite; the list (`name` ≤ 80
  characters, `starter`, 2–64 `members` with public id, `name.library` and mail key)
  in an invite, a list and a removal, with at most 8000 bytes of other content.
  `mail::open` takes a list only from its own starter, and the reader keeps a group
  by (id, starter) as a personal record `group` (`key` = 16 bytes of SHA-256 of
  `starter:id`, also its conversation's `#with=`), taking a newer list only from that
  starter. A member registers a **pass** with the hub at **Join**
  (`POST /api/mail/pass`; HMAC-SHA256 of the secret over "shelfgauge group pass v1" ‖
  0 ‖ the member's public id; the hub keeps the SHA-256 of its text in
  `mail_passes`, schema V18, with no group id) and revokes it at **Leave**
  (`/api/mail/pass/revoke`); a new personal key drops the passes. A group letter goes
  in one `POST /api/mail/group {id, from_generation, copies}`, a copy per member by
  their pass (inside one library too), answered per copy; a missing pass and a block
  are the same `not_allowed`, probation holds; the request is one letter of the day.
  Invites are ordinary letters, and so is the removal of someone who has not joined
  (they have no pass yet). The reader keeps a letter under a newer list waiting
  until the list comes, drops one from someone off its list, takes keys from the list
  only when none is pinned, and the starter's device sends its current list to a
  members who wrote under an older one (one letter for all of them found in a sync, once
  per member and version, 10 letters a day). **Larger groups** (Phase 56.12): the hub
  takes a `group_members` above 20 only when the largest invite
  (`mail::largest_invite_len`) fits `max_letter_bytes`. Invites meet the day's limits,
  so the starter's device sends them one by one, its own library's people first, keeps
  each outcome, stops at the first limit and offers **Invite the rest**; who was not
  invited yet is in the group record's `uninvited` (on the list, but written no letters
  and not told of a removal). An invite sent later carries the list as it is then. The
  others get a new list before the invites go out. A letter that opens but is out of the
  bounds the app knows stays on the hub for a newer app. **What
  the hub sees:** who sends copies to whom and when, the passes' hashes and their
  number per account; from these it can guess who is in a group together, never the
  name, the list or the text. **To a library**: a mailbox record of kind `letter` sealed to the
  library's mail key, taken only while its card is *On request* and its software said
  it reads letters (`libraries.reads_letters`, hub schema V13: `letters=1` on
  `GET /api/library/pending` and `PUT /api/library/card`; `403 closed` until then, so
  an older library never deletes a letter unread); the writer's key is kept with it.
  Each one writes a **reply allowance** (`mail_allowances`, `library_reply_days`): the
  library replies (`POST /api/library/mail`) only within it, never first. The library
  opens letters in its round, keeps them in `hub_letters` (`userdata.sqlite` v23; v24 adds
  `quote`, shown above a letter's text) and
  deletes them from the mailbox. **Dashboard → Letters** (V3 Phase 56.3;
  `routes::letters`) is the library's mailbox, laid out as Mail in the hub reader but
  rendered by the server and without JavaScript: the conversations in the sidebar, in
  place of the library's tree (Waiting, All, Automatic, or a search in the letters,
  folded as the library's search), the open one beside it, newest letter first, and the
  reply docked under it, signed with the library's name and the admin's after it when
  chosen. A reply may quote the start of a letter: the sealed letter names that one, the
  hub is told the person's newest, as without a quote. A refused reply is shown again
  with its text. The marks are on each letter in (v29: `read_at`, `no_reply_at`) and
  shared by all admins: opening a conversation marks what it shows read; **No reply
  needed** takes it out of Waiting until the person writes again. Waiting and the number
  on the Dashboard's tab use one condition (`letters::unanswered`), with the days to
  reply as the hub last said them: the page does not wait for the hub. An admin's
  personal mail is not here, only in the hub reader. Replies go out with the next round, sealed
  again once to the key `GET /api/library/mail/key/{account}` gives after
  `stale_keys`. Counters `letters_sent` and `letters_replied` per library and day;
  `hub mail pause` stops letters too. Interop vector `tests/fixtures/mail/mail.json`;
  browser check `.debug/TESTS/mail_smoke.mjs`.
- **What the hub sees, Phase 53 additions:** who writes to whom (accounts, and
  libraries for letters to them), when, and the sealed size; each person's mail public
  key and generation; whom a person allows and blocks, and their mode; which library
  may still reply to whom and until when. Never: the text, the attachments, the name
  in a letter, whether it was read. Never logged: addresses, letter ids, keys, who
  wrote to whom. A library learns nothing of its people's letters (the token never
  gets them); a library's admin reads the letters to the library.
- **Automatic letters (V3 Phase 55, concept 3.4; `hub_client::auto_letters`):** the
  library writes on events from templates its admin edits. The state is always a sealed
  record of its own (the grant, a receipt, `removed`); the letter is text beside it, so
  a template switched off, or a letter the hub refuses, changes nothing else.
  - **Events** (`Event`): Request received, Tell us more (a button on the request),
    Access granted, Declined (not for a block), Access removed (off by default), Book
    sent, Cannot share; Break and Closing by the admin's button to everyone with access.
    Invite and Password reset are texts shown with the link, never sent. Not there:
    *Copy expires soon* (no "fetched" receipt, S32), *Moved* (S16), attachments.
  - **Templates** (`letter_templates`, `userdata.sqlite` v28; also in the library's
    vault): plain text, filled in one pass, so a name or title that looks like a
    placeholder stays text; a line with an empty placeholder is left out. Each event has
    its own list of placeholders, checked on saving: `{window}` only in letters to people
    with access (S7). The title of a book no longer shown to other libraries is not
    named.
  - **Sending:** `queue` writes a row of `hub_letters` with its `event` in the
    transaction of the change it tells about, once per person, event and reference
    (`hub_auto`); `letters::send_pending` seals it (`auto`, not `by_person`, no
    `reply_to`) after the admin's replies. **Declined** and **Access removed** are sent
    inside their step, before the reply token is released (`letters::send_last`); a
    refusal there gives the letter up, an unreachable hub repeats the step.
  - **The hub's rule** (`mail::may_write_auto`, `POST /api/library/mail/auto`): only to
    an account with a live reply allowance or a live reply token of that library. A
    written reply keeps its own rule (S28). The hub cannot tell the two kinds apart,
    so `letters_replied` counts both.
  - **No loops:** only events queue a letter; a letter to the library never does.
  - **Every round** does the library's own work (`hub_sync::library_work`: decisions, the
    audience key, letters, books asked for), also a tick that does not ask the hub for
    requests because the watcher holds its call: nothing on the hub moves when the admin
    decides. Letters that fail (the day's limit, mail paused) back off like a sync.
  - **Reader:** `mail.js` says *automatic letter* for a library's letter with `auto`,
    and shows the state from the `access` record under the conversation.
- **Numbers never given twice (hub schema V11):** the internal numbers of libraries,
  accounts and devices are what the hub keeps in memory by (its limiters, the day's
  counters) and what the operator log and the CLI name. SQLite gives a new row the
  highest number + 1, so after the newest row was deleted the next one took its
  number and its state (found on staging: a new library's owner refused lookups for
  the deleted account's day). `id_floors` holds the highest number each table ever
  gave (its `AFTER INSERT` triggers), and new rows take `store::next_id!` above it.
- **Operator tools for Stage 2 (V3 Phase 56 step 1, for 0.27.0;
  `hub::operator::{LibraryDay, Outward}`):** each library's outward counters of the
  current UTC day (access requests its accounts sent, records into its mailbox, its
  answers by reply token, reads of its audience catalog, its limit refusals by code)
  are counted in memory (`HubState::count_outward`) and written by the serving hub
  with its status row into `library_days` (hub schema V9; one row per library, the
  current day only, rewritten every minute; read back at a start). A refusal is
  attributed by `operator::RefusedFor` on the response: `require_token` sets the
  token's library, the reply routes the lending library, an audience read the
  catalog's library; `count_refusals` counts it per hub and per library. `hub status`
  shows the day's sums, the mailboxes' records and bytes and the read tokens;
  `hub libraries` and `hub library <n>` the counters per library;
  `GET /api/library/state` gives the library what it did itself (`today`,
  `LibraryDay::library_own`: not its people's requests sent nor the refusals of
  their devices, `RefusedBy::Member`, which only the operator sees), shown on
  Dashboard → Hub. `hub mail pause|resume` (`mail_pause`, V9) makes `POST /api/mailbox`
  and `POST /api/reply` answer `503 mail_paused` with `Retry-After` (no limit
  refusal; the library's rounds retry, the reader says it); `[watch]
  mailbox_percent` warns about a library's mailbox by its number, and a pause is a
  warning while it lasts. **For 0.28.0** (Phases 52–55 in the same tools): the day also
  counts shared copies and their reads, letters by people, the library's replies and,
  apart from them, its automatic letters (`letters_automatic`); `book_limit` is a limit
  refusal; `POST /api/mail/group` answers `200` with an error per copy, so it marks its
  answer with the first limit code itself (`operator::Refused::by_limit`), one refusal
  per request; the pause stops every letter too, also within one library.
- **What the hub sees, Phase 56 additions:** nothing new is learned; the day's
  counts per library are kept in the database for the day (before, in memory only
  for the limits). Never per person, no history.
- **The hub's capacity (V3 Phase A, for 0.28.0; `hub::machine`, `hub::shed`,
  `hub::limits::Pruned`):** a load test (`.debug/perf-hub-v3.md`) showed tails of
  seconds at 1 000 mid-size libraries and an open-files limit of 1024 near.
  - *Open files*: the hub raises its soft `RLIMIT_NOFILE` to the hard limit before it
    binds (`machine::raise_open_files`), needs `2 × max_held_calls + 256`, warns in
    its log, `hub status` and `hub check` when short; the units set
    `LimitNOFILE=65536`.
  - *Usage counters* (hub schema V15): `libraries.used_bytes` and
    `publication_count`, kept by triggers on publications, blobs, catalog blobs,
    records and accounts (a cascade takes the children's bytes off in the parent's own
    `BEFORE DELETE` trigger, since a child's trigger no longer sees its parent), so
    every quota check and `GET /api/account` reads one row (before, sums over the
    library at every write).
  - *Readers beside the writer*: one writer connection plus a pool of read-only
    connections (`[server] db_readers`, `query_only` and `SQLITE_OPEN_READ_ONLY`; WAL
    lets them read while the writer writes). `HubState::db` is the writer,
    `HubState::read` a reader; each waits at a semaphore (`Gates`: the writer 1, the
    readers the pool's size, blob files their own) before its blocking task, so the
    blocking pool holds only work in progress. The token check and every `GET` that
    only reads run on a reader. So that a read never writes, the marks of being seen
    (`last_seen_at` of devices, accounts and libraries, the days online, the last
    opening of a publication) are kept in memory and written once a minute in one
    transaction (`Hub::flush_seen`, also before expiry and at shutdown; a crash
    loses at most a minute of marks).
  - *SQLite tuning*: every statement on a hot path is `prepare_cached` (128 per
    connection); the page cache per connection and `mmap_size` follow the machine's
    memory (`machine::cache_per_connection`); `wal_autocheckpoint` 10 000 pages and a
    `PASSIVE` checkpoint every minute on its own connection keep the WAL bounded. No
    bound `LIMIT ?` on a hot path: SQLite 3.53 prepares such a statement again at
    every run, parsing its SQL (`pull_records` and `mailbox::pull` take `limit + 1`
    rows from the iterator instead).
  - *Held calls remember what they read* (`held::Known`): the account's sequence
    number and the library's pending mark last read are kept per topic with a
    generation; a re-poll with nothing new waits without reading first and reads
    once at its end. Every signal forgets the topic, and a value is learned only when
    no signal came since its read began, so it is never newer than the database; the
    library's own answers, mailbox deletes and read-token deletes forget without
    waking. A change by another process (the CLI) is seen when the call ends.
  - *Limits that fit the server* (`machine::Machine::resolve`): `[limits]
    max_held_calls` and `max_total_bytes` and `[server] db_readers` are `"auto"` by
    default (`config::Auto`), computed from the CPUs, the memory (with the cgroup v2
    limit), the free disk and the open files: held calls min(files / 2 − 256,
    memory / 4 / 64 KiB, CPUs × 5 000), storage 70 % of free + stored, readers CPUs ×
    2 (2–16). A number in `hub.toml` wins. Resolved at start and reload; `hub
    limits`, `hub status` and `hub check` show the values with their source.
  - *Load shedding* (`hub::shed`, `[limits] shed_wait_ms`, 500): every wait at a
    gate is noted; when the smoothed wait passes the threshold, devices' and
    outsiders' reads get `503 busy` with `Retry-After: 5` (the reader and the library
    take it as a moment out of reach) until the wait stayed under half of it for
    10 s. Writes, syncs, held calls, the library's own requests and `/api/info` are
    never shed. Held calls are always held: a waiting call costs the database
    nothing, and answering it early brought it back with work 15–30 s later (a first
    version did that; the load test made it worse). `hub status` shows the minute's
    wait and the hour's sheds; any shed is a warning.
  - *Rate limiter maps* (`limits::Pruned`): the device buckets, the address windows
    and the failed sign-ins drop their stale entries when the map doubles since the
    last pruning (at a fixed size, more than 4 096 live keys made every request scan
    them all).
  - *Conditional catalog reads* (hub schema V16): each catalog blob gets a random
    `tag` at every write, answered as its `ETag`; `GET /api/catalog` and
    `/api/audience` answer `304` without reading the data when `If-None-Match` names
    it. Thumbnails may be kept a day (`private, max-age=86400`), the rest is
    `no-cache`. The reader keeps the sealed index with its tag.
  - *HTTP/2*: the hub also speaks HTTP/2 with prior knowledge (h2c) on its port, so
    a proxy could carry many held calls over a few connections; the kit's
    `Caddyfile` stays on HTTP/1.1. `POST /api/lookup` takes the hub's name from the
    URI's authority when there is no `Host` header (HTTP/2 sends none).
  - *A quieter library*: the worker's round reads `GET /api/info` once (the client
    keeps the answer 20 s, `ROUND_INFO_AGE`, shared by its clones), and its 30 s tick
    checks `pending` only while the watcher is not holding a call. Idle: 4 requests
    a minute (7 before).
  - *What the hub sees, Phase A additions:* nothing new. The marks of being seen are
    written up to a minute later; the shedding counts are per hub, never per client.
- **Instance data** (`userdata.sqlite` v6): `hub_library` (one row: hub, public id,
  handle, token), `hub_library_keys`, `hub_accounts` (per profile: role, account key,
  name, pending invite, `keys_sent`, the hub's device count and last sighting,
  `gone_at`, sync state), `hub_removals`, `hub_shelf`/`hub_outbox` as in v5 (emptied:
  format-1 publications do not open any more), `profiles.hub_only` (invited people,
  not in the picker or on `/login`).
- **Hub data** (`hub.sqlite` schema v5): libraries, accounts, devices, member and hub
  invites, publications, blobs, records, takedowns, the hub secret for fake salts and
  challenges, retired handles, spent challenges, registrations, the pause and the deny
  list. API: `info`, `libraries` (create, with a hub invite code when registration is
  `invite`, with a proof of work when it is `open`; `libraries/challenge`), `prelogin`, `login` (the 6th device answers `409 device_limit` with the
  device list; `remove_device` retries), `invites/preview|redeem`, `pair`,
  `account` (GET, DELETE = leave), `bundle`, `password`, `name`, `devices` (list,
  remove, `PUT …/name` for the own device), `library` (DELETE, `handle`, `accounts`,
  `accounts/{id}/restore`, `invites`, `owner/…`), `pairings`, `pub`, `sync`.
- **Tests**: `tests/hub.rs`, `tests/hub_client.rs` (members too), core unit
  tests and interop vectors (`tests/fixtures/publication/`, `password.json` among them);
  browser checks `.debug/TESTS/invite_smoke.mjs`, `hub_smoke.mjs`, `sgbook_smoke.mjs`,
  `hub_interop.mjs`, `password_interop.mjs`.

### Publication format (0.17.0)

Built in 0.17.0, nothing is uploaded yet. Types and decoding are in the core crate
(`shelfgauge_core::publication`, so the device decodes with the same code); building
and sealing in the app (`src/publication/`).

- **Blobs**: `manifest`, `p/<n>` (parts, 0-based), `i/<n>` (images). The manifest
  (postcard) holds the metadata (title, authors, series, the `lang` tag), the content
  key, the block count, per part its range, title, running head and progress, the TOC
  entries, the chapter ticks, the image list and the cover: everything the reader page
  derives from the whole book (`render::outline` in the core), so a device needs only
  the part it shows. A part blob (postcard) holds the book's section structure cut down
  to the part's blocks (ids unchanged; `continued` says how many sections go on from
  the previous part) and the resolved targets of its internal links (text ↔ notes).
  `PartBlob::render` gives exactly the server's `render_part` output; all parts
  together give the book again (`publication::assemble`, ids checked by
  `BookContent::from_numbered`). Only the images the text shows are published
  (`shown_images`: block and inline images, table cells included), and the cover only
  when it is one of them: the hub reader shows no cover of its own (the Showcase has
  its own thumbnails), and a cover outside the text was often half a book's size.
  With `[hub] images = "reduced"` (the default; 0.25.0) an image wider than 1080 px
  as shown (turned upright by its EXIF orientation first, as browsers show it; so are
  the catalog's thumbnails) is scaled to that width (Lanczos3; the readers limit
  images by width only) and re-encoded, JPEG q80 or PNG for transparency or at most 256 colors; the original
  stays when not smaller, undecodable within the thumbnail's limits, or an animated
  GIF (`images::reduce`). `"none"` leaves images out (the hub reader shows the alt
  text in a box); `"original"` keeps the book's bytes.
- **Sealing**: raw deflate (`flate2`; `DecompressionStream("deflate-raw")` on the
  device; image blobs in stored blocks since 0.25.0, level 0: the same format) → padding (`[len u32 BE][data][zeros]` up to the bucket: 256 bytes, then
  each size plus an eighth) → AES-256-GCM with the book key (`aes-gcm`; WebCrypto on
  the device; the core crate does no cryptography). A blob is
  `[format version u16 BE][nonce 12][ciphertext + tag]`; associated data
  `[version u16 BE][publication id 16][path UTF-8]`. The version is checked before decrypting (unknown versions are
  refused with a clear error) and authenticated through the associated data.
- **Version 2** (0.21.0): the envelope is
  `[version u16 BE][header length u16 BE] [header][nonce 12][ciphertext + tag]`; only the manifest has a header (`KeyHeader`,
  compact JSON: library id, key scope `library`, key owner, `key_id`, the book key
  sealed as a `book_key` record under the library key), authenticated as part of the
  associated data (`… ‖ path ‖ 0x00 ‖ header`). Version 1 is not read any more.
- **Versions**: `FORMAT_VERSION` (2 since 0.21.0) and `SUPPORTED_VERSIONS`; postcard is not
  self-describing, so any change to the format types or to the model is a new format
  version.
- **Refusals**: DRM-protected books; SVG and other non-raster images are left out.
- **Tests**: `tests/publication.rs` decodes the publication of every synthetic book in
  every split mode and compares part HTML, TOC, progress and the rendered text with the
  server's; interop vectors for the browser side are in `tests/fixtures/publication/`
  (encryption from a fixed key, nonce and padded plaintext; a raw deflate stream; a
  whole sealed publication; regenerate with `SHELFGAUGE_WRITE_VECTORS=1`).

### Hub server (0.18.0)

`src/hub/` in the app crate, `shelfgauge hub` in the same binary (no feature flag).
Built in Phase 24 (0.18.0); the reader app (Phase 26) and the instance side (Phase 25) are below.

- **Data directory**: `hub.toml` (`hub::config`: `[server]` bind/port/allowed hosts/
  base path, default `127.0.0.1:8743`; `[accounts]` registration `invite` | `open`,
  `max_accounts`, `invite_days` — since 0.21.0 `[libraries]` with `registration`,
  `max_libraries`, `invite_days`, `new_libraries_per_address_per_day`, `expiry_days`,
  `member_invite_max_days`, and `[passwords]`; `[quotas]` per account bytes/publications/devices
  — since 0.21.0 bytes and publications per library, `max_devices` (5) per account;
  `[limits]` `max_blob_bytes` 64 MiB, `publication_expiry_days`, per-device and
  per-address request rates), `hub.sqlite` (own `user_version` migrations: accounts,
  devices, pairings, invites, publications, blobs, takedowns, records) and `blobs/`
  (`<2 hex>/<publication id>/manifest|p/<n>|i/<n>`, paths built only from parsed ids,
  written to a temp file and renamed). A new hub is created only with an explicit
  `--data`; `main` branches to it before any library is opened.
- **Accounts and tokens**: the public account id (128 random bits) is in the API and
  the recovery code, the internal integer id in logs and `hub accounts`. Device
  tokens, pairing secrets (10 minutes, single use) and invite codes (one-time,
  `invite_days`) are 32 random bytes in base64url, stored as SHA-256 of that text; at
  registration the instance sends `recovery_hash` = base64url (unpadded) of SHA-256
  over the recovery secret's base64url *text* (not its raw bytes; `Secret::hash`),
  `POST /api/recover` the secret's text.
  Revoked devices keep their row (`revoked_at`) and lose access.
- **API** (JSON, binary fields base64url; `Authorization: Bearer` on all but `info`,
  `account` create, `pair`, `recover`): `GET /api/info` (format range, limits,
  quotas, registration), `POST/GET /api/account`, `POST /api/pairings` (new pairing
  secret), `POST /api/pair`, `POST /api/recover`, `GET /api/devices`,
  `DELETE /api/devices/{id}`, `GET /api/pub` (the account's publications with sizes and last
  opening), `PUT/GET /api/pub/{id}/{blob}` (raw sealed blobs; a PUT must parse as an
  envelope of a supported format version; the first blob creates the publication),
  `DELETE /api/pub/{id}`, `GET /api/sync?since=N&limit=M` and `POST /api/sync`.
  Errors are `{"error": code, "message": …}` and never echo the request; another
  account's publication answers `404` exactly like a missing one (also for `PUT`,
  which never overwrites it), a taken-down one `410`.
- **Sync records**: `(kind, id)` per account with `kind` in `shelf_item`,
  `annotation`, `position` and an opaque ciphertext; every change gets the account's
  next `seq`, a deletion keeps the row as a tombstone (`data: null`) with a new `seq`.
  A pull answers records after `since` in `seq` order with a cursor `seq` and `more`.
  A pushed record may carry `base`, the newest `seq` of it the client has seen (0:
  none): the hub applies it only if it holds nothing newer, so a late push (a device
  back online) never replaces a newer version (V3 Phase 53.6). Refusals are per
  record: `seqs` has `null` in its place, the others are applied; a refused one takes
  no `seq`, asks no quota and wakes nobody (`seq` is the last applied, or `null`). The
  very bytes the hub holds, pushed again with a `base`, answer the kept `seq`. Without
  a `base` (a 0.27 client, and the kinds with one writer) a record is always applied.
- **Limits**: body limits per route (64 KiB JSON, 16 MiB / 500 records per push, 1 MiB
  per record, `max_blob_bytes` per blob), quotas checked inside the write transaction
  (a refused blob is not written, a refused push stores nothing), a token bucket per
  device and a fixed hourly window per client address for the routes without a
  token. Expiry (`publication_expiry_days`, last opening = the last manifest fetch,
  written at most hourly) runs on start and daily; `hub takedown` deletes a
  publication and remembers its id.
- **Public hub readiness** (0.20.0):
  - *Client address* (`hub::limits::client_key`): the TCP peer; for a peer in
    `[server] trusted_proxies` (addresses or CIDR ranges; loopback by default since
    Phase 30.5, empty before) the
    rightmost `X-Forwarded-For` entry that is not itself trusted (Caddy replaces a
    client's value, nginx's `$proxy_add_x_forwarded_for` appends to it; both are
    right this way). No usable value, or an untrusted loopback peer, gives the shared
    budget, never the proxy's own address. IPv6 clients are keyed by their /64. This
    is the hub's exception to "forwarded values are never read" (the library's rule,
    above, is about reach, not budgets); the address is never logged.
  - *Open registration*: `new_accounts_per_address_per_day` (3; counted only on
    success, in memory; invite codes are not counted) answers `429 account_limit`
    with `Retry-After`. `[limits] max_total_bytes` bounds blobs + records of all
    accounts: a write that grows the total beyond it answers `507 hub_full` (a
    replacement that does not grow, a smaller record and a deletion pass); the total
    is one row, `hub_bytes`, kept by triggers on `blobs` and `records` (migration 3;
    foreign key cascades fire them too), so a check reads one number;
    `GET /api/info` has `accepting` (cached for a minute, since the route has no
    token). `[accounts] account_expiry_days` deletes an account none of whose devices
    made a request for that long, with everything it stores (daily, with publication
    expiry; both in transactions of 20 with a short pause between, so requests are
    answered meanwhile); `hub delete-account <n>` does it by hand. No proof of work (accounts are
    bounded by these controls and `max_accounts`).
  - *Own quotas*: migration 2 adds nullable `max_bytes`, `max_publications`,
    `max_devices` to `accounts` (NULL = the hub's `[quotas]`, 0 = no limit), set with
    `hub quota <n>`; `store::effective_quotas` is used by pairing, recovery, blob
    reservation and push, and `GET /api/account` reports the effective values
    (`/api/info` the hub's).
  - *Operator*: `[operator]` `name`, `contact` (one line each), `terms_file` (a plain
    UTF-8 file in the data directory, at most 64 KiB, read when the hub opens);
    `GET /terms` renders it escaped, paragraphs on blank lines, with a link only for a
    `mailto:` address or an `https://` URL, without the app script and not cached by
    the worker. `/api/info` has `operator {name, contact, terms}`; the reader's This
    device page shows them.
  - *`hub check <url>`* (`hub::check`): renders the shell pages, the worker and the
    manifest with the URL's base path, fetches every embedded file from the hub and
    compares bytes and the start page's CSP. With the same version this proves what
    the hub serves now to this client — not what it serves others or what a device
    has cached.
- **Deployment kit** (Phase 30.5): `deploy/hub/` holds the `Caddyfile` (site address
  from `SHELFGAUGE_HUB_DOMAIN`, no access log), the systemd unit and
  `hub.toml.example` (a test keeps it valid); `docs/HUB.md` is the guide (ngrok on a
  laptop, then a VPS). Not packaged for crates.io (`exclude`). TLS stays outside the
  hub. `trusted_proxies` defaults to `["127.0.0.1", "::1"]`, since Caddy and the ngrok
  agent run on the hub's machine and append `X-Forwarded-For` (a local process can
  thereby choose its own public budget; `trusted_proxies = []` turns it off). A hub on
  loopback logs at start what a proxy in front of it needs (`hub::log_start_hints`:
  an empty `allowed_hosts`, an empty `trusted_proxies`), and a request refused by
  `Host` is logged with the name (escaped) once per name, for the first 32 names,
  then at debug level without it.
- **Layers**: the request trace (`request{id, method, route, account}`), the hardening
  headers with the §11 CSP (`script-src 'self' 'wasm-unsafe-eval'`,
  `img-src 'self' blob:`, no inline code) and `Referrer-Policy: no-referrer`, and the `Host` allowlist
  are shared with the library server (`web::security`, `web::trace`); no reach
  classification, no `Origin` check and no CORS (a bearer header is no ambient
  credential; the instance's client sends no `Origin`). API answers are `no-store`.
- **Reader shell**: `/` and `/pair` (`templates/hub/home.html`) and `/r/{id}`
  (`templates/hub/read.html`, for any well-formed id) are static pages, rendered
  without a database lookup (no existence oracle), with their files under `/assets/`:
  the app's own from `assets/hub/` (excluded from the library's assets) and the
  library's reading files `style.css`, `reader.css`, `theme.js`, `app.js`,
  `reader.js`, `icon.svg` (shared, so the reading view is the instance's). See
  "Reader app". **One reading view** (V3 Phase 53.5): the markup of the reading view
  is written once, in the partials `templates/partials/reader_search.html` (the
  search in the book), `reader_tools.html` (Aa, Note, Bookmark, Focus mode),
  `reader_sidebar.html` (the book's card, the list actions and the pager, the tabs and
  their panels), `reader_article.html` (with `reader_nav.html`), `reader_bars.html`
  (the running head and the status line) and `reader_settings.html`, which both
  `read.html` and `hub/read.html` are made of; they read one value,
  `web::reader_view::ReaderView` (with `FindPanel` and the lists), which the library
  fills for one part and the hub leaves empty (`ReaderView::shell`) for its app to
  fill in. `tests/reader_markup.rs` compares the two pages' regions (the top bar's
  reader controls, `.sidebar-head`, `.reader`, `.running-head`, `.status-line`,
  `#reader-settings`: every element's tag, `id`, classes, `data-*` names, `title`
  and `aria-label`, in order) and allows only a listed set of differences, each with
  its reason (the hub's `.status-marks`; the text, the parts' bars and the track's
  ticks, which the hub's app fills in; the card's title and the article's saved
  position and progress, set by `hub.js`). The library leaves out the Contents tab
  of a book without contents, the hub's app removes it. `partials/sidebar_resizer.html`
  is the frame's resizer of `base.html`, `hub/read.html` and `hub/mail.html`.
  **One way between parts** (V3 Phase 53.5): `read.html` loads `assets/parts.js` (shared
  with the hub, see "Other parts in the same page" under "Reading view"), `reader.js`
  and `assets/read.js`, the library's provider and the start of both. Its `render`
  fetches the address as the browser would load it, parses the page (`DOMParser`) and
  puts in what a part changes: the title, the article's `data-*`, the part title, the
  parts' bars, the text, the contents, the lists (so marks made on another device
  appear, as on a page load), the search of the address, the running head, the progress
  and the track. There is no route for it, and the same address without scripts or in a
  new tab is the same page. The fragment of a redirect (`?at=`, `?progress=`) is not
  known to `fetch`: the block of `at`, or the one at the share (`blockAtShare`, shared
  with the hub), is put into the address. An error, a redirect out of the book (the
  sign-in, the choice of a profile), other versions of the scripts or styles (the
  library updated) or another profile load the page instead.
- **Tests**: `tests/hub.rs` (router with a settable clock: invites, pairing expiry and
  single use, recovery, revocation, blob round trip, account isolation, quotas,
  expiry, takedown, sync paging and tombstones, body limits, rate limits, trusted
  proxies, the account limit, a full hub, own quotas, account deletion and expiry,
  terms, `Host`, shell, base path), `tests/hub_client.rs` (`hub check` against a
  served and a tampered hub) and `tests/logging.rs`
  (`hub_secrets_and_publication_ids_are_never_logged`).

### Exchange between hubs (V3 Phase 58, for 0.29.0)

`hub::network` (names, keys, calls) and `hub::remote` (requests and answers); the core's part
is `shelfgauge_core::network`. Between hubs go `lookup`, since Phase 58.1 `mailbox`,
`withdraw`, `reply`, `keep`, `release` and `revoke`, and since Phase 58.2 `person` and
`letter`.

- **The name** (`HubConfig::network_name`): `[network] name`, else the only entry of
  `allowed_hosts`; `None` (no exchange) with `exchange = "off"`, below a `base_path` or
  without one clear name. A library whose card names another host is refused to other
  hubs (`no_exchange`), where the card would look like changed keys; `hub status` counts
  such libraries.
- **The key:** Ed25519, made once (`network_key`, hub schema V20), published with the name
  in `GET /api/info` (`network: { v, name, generation, public }`, `null` without
  exchange). `generation` is 1 until there is a rotation.
- **A call** is `POST /api/hub/forward`: the JSON `{ v, from, to, at, op, body }`, the
  signature (label `hub_stamp`) over the raw body in `x-shelfgauge-signature`. The receiver
  checks the version, `to`, `from`, the time (10 minutes), the operator's rule, the
  signature against the pinned key, then the peer's day. There is no list of seen calls:
  only the receiver could replay one, and every operation may be repeated.
- **Pins** (`peers`): the key is read from the peer's `/api/info` at the first contact, whose
  `name` must be the host asked. A bad signature refuses only that call and makes the hub
  read the key again, at most hourly; before an outgoing call it is read again once a day.
  Another key found **there** sets `changed_at` and `seen` (that key, for the operator): no exchange either way until
  `hub peers forget-key`. So junk in a hub's name cannot cut it off.
- **Outgoing calls** (`HubState::forward`) are guarded, since any signed-in person names the
  host: `peer_url` (a DNS name, no port), the resolver `PublicOnly` (only public
  addresses, and they are the ones connected to), no proxy, no redirects, 256 KB answers,
  7 seconds, 16 at once and 2 per hub, one error for every failure
  (`424 peer_unreachable`). A turn is held until the call ends, also when the asker is gone.
  Reads of a stranger's `/api/info` have 4 turns of their own and take none of ours.
- **Limits:** the hub-wide `new_peers_per_day` counts apart for our people and strangers,
  below it 20 first contacts a day per account and per stranger's address; lookups from
  other hubs that find nothing, 200 a day per address (a hub may have any number of
  names); 60 first contacts and bad signatures an hour per address. A `deny` covers the
  names below it.
- **`[network] private_peers`** lifts the address and port rules for the hubs it names; on
  loopback they are called over plain HTTP (`tests/network.rs`).
- **Requests to another hub** (Phase 58.1, `hub::remote`).
  `POST /api/mailbox` with `hub`: the person's hub checks them (probation, the day, the mail
  pause), registers the reply token, stamps the ids and address and passes the sealed record
  on. The library's hub keeps the sender in `remote_accounts` (schema V21; an id always
  with its hub) and applies its limits per person again; one hub's people fill at most a
  quarter of a mailbox. Only libraries that say `remote=1` on `library/pending` get such
  records (`libraries.takes_remote`), the others are `closed`: an older one would delete what
  it cannot open. After `peer_unreachable` the same record may be sent again: the token
  stays, and the answer says `handled` when the library handled the record since.
- **Answers from another hub:** a reply token is held on both hubs, each naming the other
  end. `POST /api/reply` finds the token here and passes the record on; the account's hub
  takes it only from the hub and library the token was given to. `reply-tokens/keep` asks
  each account's hub, which decides: a token it leaves out goes here too, a hub that gives no
  answer changes nothing. `release` and `tokens/revoke` end the token here at once and tell
  the other hub once, without waiting; a lost call is made good by the next `keep` or the
  token's expiry, and so is an account deleted at home. Only a token that is gone is `401`
  for the library; every other refusal of that hub is `424`.
- **Two allowances per hub and day:** `requests_per_peer_per_day` for look-ups and new
  records, ten times that for the rest, so a used-up day holds up no removal.
- **No queue:** `peer_unreachable` means *unknown*; the caller repeats. No error between
  hubs is `401`, which would sign a person's device out.
- **Ids of another hub:** a hub makes up its ids, so it could claim any. What is kept or
  compared about a party of another hub is its **network id**
  (`shelfgauge_core::network::network_id`, a hash of the hub's name and the id); calls
  carry the hub's name and the id itself, and each side works the network id out. The
  context of a record sealed between hubs has both network ids and a mark of its own, so a
  record within a hub never passes for one between hubs. A message under a grant key
  has the mark in its associated data. A lookup answers the library's own id, for which its card is signed.
- **The library's round and a silent hub** (Phase 58.1): an error about one person's own
  hub (`424`, `hub_denied`, `hub_key_changed`; `ClientError::is_other_hub`) holds up only
  that person. Removals and unblocks run before the answers, a block does not wait for its
  answer, a changed audience key becomes current without the people whose hub is silent
  (they get it later), and no such error ends a grant. Such a hub, or a person their hub
  refuses, is asked again after 1 minute, then twice as long each time up to 6 hours
  (`hub_waits`), not at every round; a record from that hub ends the wait. The tries count
  against the day's writes of the reply token, so a `429` there holds up that person only.
- **Taking back** (Phase 58.1): the read token works before the answer has arrived, and
  another hub can hold the answer up, so Remove access, the end of trust, Decline and Block
  also end a grant still `allowing`. A Decline or Block is remembered (`hub_removed`) when
  the admin decides, not when it is delivered.
- **The library's side** (Phase 58.1, `hub_client::elsewhere`, `userdata.sqlite` v31).
  `hub_mailbox`, `hub_grants` and `hub_blocks` keep `hub` and `hub_account` (the id there)
  for a person of another hub, and `account`, `sender_library`, `hub_removed.account` and
  `hub_trusted.library` are then network ids, so an id claimed by a hub never meets one
  trusted here. `elsewhere::bound` gives what a record is sealed to, `elsewhere::key` the id
  to keep. The library's hub is named as in its card (`HubUrl::address_host`). The address
  kept is the full one (`name.handle@hub`). *Automatic* is for the own hub only: another
  hub says itself who its people are. Reply tokens of other hubs are kept again every 3
  days, all in one call, which finds accounts deleted there.
- **Letters between hubs** (Phase 58.2). `POST /api/lookup` of a person's address on another hub, or of
  an `account` with `hub`, asks that hub (`person`) for their ids, address and mail key.
  `POST /api/mail` with `hub` passes the sealed letter on (`letter`) with the sender's ids,
  address and mail key as this hub holds them; both hubs count it for the sender. The seal is
  bound to both network ids and the mark (`mail::Envelope::between_hubs`); its record id on
  the recipient's hub comes from the sender's network id; the stamp has `hub` (hub schema
  V22, `mail_stamps.sender_hub`).
  - **Who may write** is decided by the recipient's hub from what it knows itself. A person
    of another hub: only in `contacts` mode and when allowed (`mail_allow_elsewhere`): the
    recipient wrote to them, or allowed them (`/api/mail/allow` with `hub`; their hub is
    asked who they are if nothing here says it). A library: only an account that wrote to
    it (`mail_awaited`, noted before the letter leaves) or whose reply token it holds. The
    library's own hub checks its reply allowance (`mail_allowances_elsewhere`) too.
  - **A lost answer:** `peer_unreachable` is *unknown*, the same letter may be sent again.
    The recipient becomes one of those the writer takes letters from only when an answer
    comes; until then their reply is refused. With the sender's day used up the letter is
    passed on as `spent`: the other hub answers only one that is there already. As within one
    hub, a letter that the recipient's device took is not remembered there: sent again it
    comes again, and the reader drops it if it still has it.
  - **A library's calls** about letters (`letter`, `person` for a key) are counted in
    `Network::library_calls` whatever comes of them, up to `library_letters_per_day`.
  - **The library:** `hub_letters` has `hub` and `hub_account` (`userdata.sqlite` v32), and
    replies and automatic letters go to people of other hubs too. A hub that does not
    answer holds up the letters to its people (`hub_waits`), and no removal; one that is slow
    gets 20 seconds a round (`HUB_TURN`). What is about
    the letter reaches the library as it is, the other hub's limits and pauses as
    `424 peer_refused`, never as something about the library itself (`remote::for_letter`).
  - **Group conversations** stay on one hub (S21): a letter with a group is not sealed
    between hubs, and the group of one that comes is left out (`mail::open`).
- **`POST /api/library/lookup`** answers for a library of another hub, with `hub`, only when
  the body says `remote: true`: an older library would trust the bare id.
- **Direct reads** (Phase 59): the catalog and the shared books of a library of another hub
  are read there by the reader itself, with the grant's read token alone, so their size and
  times do not go through the person's hub. Everything else goes through it.
  - **CORS** (`let_other_hubs_read` in `hub::api`) is on `/api/audience/*` and `/api/lent/*`
    only, never `*`: `Access-Control-Allow-Origin` names the asking origin when it is that of
    a hub this one exchanges with and whose key is pinned (`HubState::admits_reader`).
    Preflights and refusals are open to any hub's origin, so that nobody without a token can
    try out which hubs this one knows.
    Without credentials; the read token stays the only right.
  - **Which hubs a page may read from:** `GET /api/account` answers `reads_from`, the origins
    of the hubs whose libraries hold a live reply token of the account, as far as the hub
    exchanges with them (`HubState::reads_from`). The public page's header says
    `connect-src 'self'`: it is the same for everyone and tells nobody whom the people here
    read from. `store.js` (`refreshReads`) keeps the list in the cache `shelfgauge-reads`, an
    entry per account; `sw.js` (`withReads`) puts the origins of all accounts of the browser
    into `connect-src` of each page it serves and into `data-reads` of its body. A page
    opened before that is loaded once more when a catalog or a book needs it
    (`ensureReads`). Without a Service Worker nothing is read from other hubs.
  - **Ids in the reader** (`assets/hub/elsewhere.js`): `access`, `pin`, `contact` and `letter`
    records of a party of another hub have its network id as their key and `hub` with
    `hub_library` or `hub_account` for the calls; a shelf item has `hub`. The catalog's blobs
    are bound to the library's own id.
  - **`peer_unreachable`** leaves a request, a book asked for and a letter `sending`: sent
    again with the same id. A look-up without an answer (`KeysNotNow`) never counts as changed
    keys. What the app asks by itself leaves such a hub alone for an hour (`isAway`). A request is
    cancelled only when the other hub said so; an answer that a sync took while a request was
    sent again is never overwritten (`stillOpen`).
  - **Blobs** of a shared book from another hub are fetched by the page, not the Service
    Worker, and kept under this hub's `/api/lent/` paths in `shelfgauge-blobs`, so that they
    are counted and dropped like the others; a `410` there closes the book too.
  - Browser check: `.debug/TESTS/multihub_smoke.mjs`.

### Deployment of the public hub

The hub serves the reader app that decrypts the books on every phone, so a deploy
changes code all its readers run. Only tagged releases reach the project's hub, each
after the maintainer's approval: `release.yml` publishes `SHA256SUMS` and a build
provenance attestation of the archives; `deploy.yml` updates a staging hub (same
server, own name, port and data) and then, behind a GitHub Environment with a
required reviewer, production. The job's SSH keys are forced commands of
`deploy/hub/update.sh`, one per hub, which take only a version, check the sum and the
attestation on the server (`gh attestation verify` against the release's bundle,
signer `release.yml`, ref `refs/tags/vX.Y.Z`), copy the database (migrations go
forward only), switch a per-hub binary link and roll back when the hub does not
answer the new version. Development builds go to staging by hand
(`push-staging.sh`), never to production. `deploy/hub/setup.sh` builds the whole
server (key-only SSH, firewall, unattended security updates with a nightly reboot,
Caddy, the units, backups, a site check) and can be rerun; details in `docs/HUB.md`.

### Reader app (0.18.0)

Phase 26: `assets/hub/` (`hub.js` pages, `store.js` IndexedDB and API calls,
`crypto.js`, the WASM module `pkg/`), plain JS modules, no framework, no Node build.

- **Accounts** (0.21.0, `assets/hub/account.js`): **Sign in** (`/signin`, address and
  password; at the device limit the page lists the devices to remove one), **Invite**
  (`/invite#…`: the library's name and `@handle` before anything is spent, then name,
  display name, colour and password), My account (`/device`: per account the address,
  devices with **Remove**, **Change password**, **Leave library**,
  **Sign out**), notices of a new device and of a password changed elsewhere. Several
  accounts per browser: the registry database `shelfgauge-reader` and one database
  `shelfgauge-account-<id>` per account (keys non-extractable, records, outbox,
  copies). A book opens with the library key generation its manifest header names (an
  unknown one pulls once, then says a newer library key is needed). A `401` drops that
  account only.
- **One account is active** (V3 Phase 53.3): all accounts in a browser are one person's
  (switching asks for no password), several of one library too, and every page shows the
  active one alone. The avatar in the top bar (`hub/base.html`; not in the reading view) is a link to My
  account (`a.account-link`; it asks about a letter begun, `mail.hasDraft`); on My account
  itself it opens the menu (`details.account-menu`, `showAccountMenu` in `hub.js`): the
  other accounts, **Add account**, **Sign out**, **Sign out of all accounts** (with more
  than one). `switchTo` pushes what waits (2 s at most), makes the account active and opens
  its Bookshelf. The registry keeps `current` and each account's `used_at`:
  when the active one is signed out or dropped, the last used of the others follows
  (`store.forget`). Accounts are named by `name.handle` with the library's name.
  - *A page keeps its account.* `store.current()` is the account active when the page
    first asked; a switch in another tab arrives over the `BroadcastChannel`
    `shelfgauge-account` (`store.onAccountChange`): the page says "Now as …" with
    **Reload**, writes on to its own account, and no longer pulls or downloads ahead. A
    page the browser kept and shows again (Back) reloads. A hidden page looks only when
    it is shown: a phone freezes hidden pages, and a read begun there would hold up the
    database for every other page. Each history entry of an open
    book names the account it was shown as (`sgAccount`); loaded as another one it loses
    its part and place (`dropOthersPlace`), which would become that account's.
  - *Accounts not active are not synced*, so that the hub is not shown at every visit
    that they are one person's. Only what waits in their outbox is pushed, after the
    active account's sync (`sendOthers`); a push the hub refuses as older pulls that
    account (Phase 53.6). A letter not sent waits for **Send again** in its own account.
    The dot, on the avatar and in the menu, counts letters already here; with `expiry_days` on, the menu says when
    an account was not used here for longer than half of it.
  - *Books of another account* (`findAccount`): what the active account has here, then the
    hub asked as the active account, then what the others have here, which offers
    **Switch and open**. The hub is never asked as another account by itself; a book no
    account here is known to have offers to try as those of other libraries. A book
    file of another account's library asks alike (`bookfile.OtherAccount`).
  - *Signing out* keeps the cached blobs of books another account here has. Sign out of
    all accounts runs on a fresh `/device`, where nothing writes into an account just
    forgotten; it names the accounts whose marks could not be sent and asks once more.
- **Pairing** (`/pair#<secret>.<account key>`; since 0.21.0 only the owner's phone,
  also through `/r/<id>#pair=…`): the fragment is removed from the
  address and the history (`history.replaceState`) before anything else; only the
  secret goes to `POST /api/pair`, with the device name (from the user agent, e.g.
  "Chrome on Android") sealed with the account key. The account key becomes two
  **non-extractable** CryptoKeys (AES-GCM, HMAC) kept in IndexedDB
  (`shelfgauge-hub`: `state` → pairing and pull cursor; `records` → the account's
  records as the hub has them, still encrypted); the raw bytes are dropped. Pairing
  with another account clears the stored records. `navigator.storage.persist()` is
  asked for. A `401` forgets the pairing and the records.
- **Unpaired** browsers make no API call: the shelf and `/r/<id>` say "This device is
  not paired" with instructions, never content.
- **This device** (`/device`, 0.19.1; behind the avatar, a person icon
  in the shared shell, replaced by `hub.js` with the active account's initials on a
  palette color picked by a hash of the account id, `.avatar` of the library; cached by the
  worker like the other pages; the reading view's home link, the outline
  logo shown on a phone, leads back, and so does its sidebar's book link when the
  catalog kept here lacks the book: `linkBookCard` in `hub.js` points it at the book's
  card in Explore otherwise): the active account's address and library name (else
  `@handle`),
  the device name (`GET /api/devices`, the `current` entry, opened with the account
  key), last sync (`state["synced_at"]`, written when a pull reaches the hub's newest
  record) and the outbox count, local counts (`store.offline()`, book file copies)
  and `navigator.storage.estimate()`/`persisted()`, the account's usage and quotas
  (`GET /api/account`), the hub's address and version (`GET /api/info`). **Remove
  downloaded books** empties `shelfgauge-blobs` and the `offline:*` flags (book file
  copies stay). **Forget this device** pushes the outbox, revokes the own device
  (`DELETE /api/devices/{own id}`), then `store.forget()`; offline, after a second
  confirmation naming the unsent changes, it forgets locally only. No new API, no
  record kind: the profile's name and colour are not on the hub (a sealed `profile`
  record could add the library's avatar later).
- **Shelf** (`/`): pulled records (`GET /api/sync`) are stored encrypted and opened
  when the page is drawn; a shelf item counts only if its record id equals
  `shelf_id` of its content key. "Currently reading" (with a position and no finished
  mark, newest first), then the other books by title ("On the shelf"), each with its
  library's name. Every book with a position has the finished toggle (writes the
  position record with `finished_at` and a new `updated_at`; `savePosition` carries
  the mark over); the books under "On the shelf" have **Remove from the Bookshelf**
  (0.23.0): after a confirmation the reader writes a tombstone of the shelf item
  (`store.remove`, a record with `data: null` and a local `deleted_at`, pushed as a
  deletion; a pulled record older than that local deletion does not undo it) and
  drops this device's book file copy and cached blobs. Offline it shows the books as
  of the last pull; the changes wait in the outbox.
- **Reading view** (`/r/<id>?part=<n>`): the shelf item gives the book key; the
  manifest and the part are fetched, opened (`crypto.js`) and rendered by the WASM
  module, and the page — the instance's `read.html` markup — is filled in (title,
  part navigation, contents, running head, progress, chapter ticks); then `reader.js`
  is loaded and started (`shelfgaugeReaderStart`, by `assets/parts.js`). **Other parts in the same page** (Phase 41.1): every navigation of
  `reader.js` goes through its `go`, and `app.js`'s arrows and the links of the book
  through `window.shelfgaugeGo` (`go` in `assets/parts.js`, the way between parts
  shared with the library's reader since Phase 53.5; `hub.js` gives it a provider:
  `samePart`, `render` = `renderPart`, `reset` = the opening notice closed; in the
  library the provider is `assets/read.js`, above); another
  part, or this one at another address, is shown in the page: the start's
  `AbortSignal` is aborted (every listener of `reader.js` is registered with it, its
  timers, frames and observers do nothing after it, and its `onAbort` cleanups save
  the position and remove what it added outside the text), the address changes, the
  page puts back what a part changed outside the text (`resetPart` in `parts.js`: the
  way back, the search of another address, the phone's sidebar), the part is rendered
  (the provider's `render`), `parts.js` goes to the address's block (or the top) as a
  page load would, starts `reader.js` again (which puts a saved place's line exactly),
  puts back an entry's scroll after Back or Forward, and says the part to a screen
  reader.
  The book, its parts and text in WASM, the sync and the sidebar's lists stay. Reading
  on into the next or the previous part replaces the history entry, a jump (the
  contents, a note, a search hit, the track, a list's place) adds one; `popstate`
  shows the entry's part at the place it was left (the block and how far into it, since
  images arrive after the text: kept by address in the page for Back and Forward, and
  as `sgPlace` in `history.state` for an entry left by a link, which a page loaded anew
  still has), so Back returns from a jump and "Back to text"'s `history.back()` stays
  in the page. A link pressed again while its part is on the way does nothing. A swap
  that fails loads the page anew. A debug build counts `reader.js`'s listeners on `window`
  and `document` (`window.sgListeners()`) and logs one without a signal. Pages of other parts (notes in a panel) come from
  `window.shelfgaugeSource.page`, rendered on the device; images are fetched,
  opened and shown through `blob:` URLs when an `<img data-image>` appears (also in
  note panels). The track's `?progress=` picks the part by the manifest's progress
  ranges and the block by `reader.js`'s rule. Reading settings are kept in this
  browser (`theme.js` with `data-local-settings`). Decrypted text exists only in
  memory and the page. A publication that is gone from the hub (expired, removed,
  taken down) with no copy here says so with a link back to the shelf.
- **Books kept on the device** (Phase 31.3): a hub publication is on the device as a
  whole before it opens: `downloadBook` in `hub.js` lists its blobs (the manifest,
  every part and image), looks up which are not in `shelfgauge-blobs` yet
  (`store.missing`), and fetches those four at a time through the worker in a
  download view (title, a progress bar, "`<n>` of `<total>`", **Cancel**); a blob
  still not in the cache after its answer means a full storage ("Not enough space",
  the book does not open: reading on the phone is offline only); the hub out of reach
  stops it with **Try again**, which fetches only the missing blobs (the cached ones
  stay). Then the book is flagged `offline:<publication>` and opens at its position;
  a kept book opens without the view. `navigator.storage.persist()` is asked at a
  device's first download. Without a Service Worker controlling the page (none in the
  browser, or a reload that bypassed it) the book opens from the network as before
  and is not kept. Book files never download. The copy goes only with the book: when
  its shelf item goes (a removal on any device, **Delete for everyone** in the
  library: dropped at the device's next sync), by **Remove downloaded books**, by
  signing out, or at once on an operator's takedown (`410`); a `404` (expiry, or a
  deletion whose tombstone the device has not pulled yet) keeps it.
- **Books ahead** (Phase 41.2): the shelf's books come to the device before they are
  opened. After a successful sync (the shelf page, the reader's `Sync`, My account)
  `startAhead` downloads them one at a time, newest first, through `fetchBlobs` (the
  fetching of `downloadBook`, without its view): the manifest (its fetch counts as an
  opening on the hub), the book key, the WASM reader for the list of blobs, then the
  missing blobs; flagged `offline:` as at an opening. "Download books ahead" on
  My account → On this device (`localStorage` `sg-ahead`): **All on the shelf** (the
  default), **Currently reading** (books with a position), **Off**; a book asked for
  offline with **Download when online** (`sg-ahead-wanted`) goes whatever the
  setting. Limits of the app's own, not settings: none with Data Saver on
  (`navigator.connection.saveData`, Chromium only), none past 1 GB of the app's
  storage (`estimate().usage`) or with less than 200 MB of the quota left, never a
  book past 50 MB (counted while it downloads, since the manifest has no sizes: its
  blobs are deleted and it is listed in `sg-ahead-large`, to download when opened); a
  download at opening is never limited. It runs only while the page is visible
  (paused when hidden), in an open book one blob per idle moment
  (`requestIdleCallback`); the hub out of reach stops it until the next successful
  sync. Then the worker is asked once to keep every reading font not kept yet
  (`keep-fonts`). My account shows the queue's state ("Downloading 2 of 5 books",
  "Paused: Data Saver is on", …) and whether marks wait to be sent; the reader's
  status line shows `i-cloud-off` while records wait after a failed push (`Sync`), gone
  after a push that went through. Beside it an envelope (`.status-mail`, a link to Mail)
  shows while there are unread letters, by the same count as the Mail tab
  (`mail.refreshTab`): of the letters already taken in on this device, so one that comes
  while reading waits for the Bookshelf or Mail. Both only with the page numbers. Offline, a book not on the device says it comes by
  itself (All on the shelf) or offers **Download when online**; Explore names the
  day of the kept catalog (`kept_at` of its index). No Background Fetch or
  (Periodic) Background Sync: Chromium only and experimental (MDN, 2026-11-25).
- **The hub as a mailbox** (Phase 31.6): a short `publication_expiry_days` (a hub
  setting, default 0 = never; `/api/info` names it) keeps books on the hub only for
  a few days; nothing else on the hub changes. A shelf book whose copy is gone, with
  none on the device (`!found.sealed`, or a `404` during the download), opens
  `askLibrary` in `hub.js`: a `book_request` (the catalog book id of the shelf item's
  content key, `requestBook` in `showcase.js`, later than an earlier answer kept
  here), the library's online line, and a look every 15 s (a sync); the book opens
  when its shelf item names a new publication, a refusal or the item leaving the
  shelf ends the wait. A republish gives a new publication id; the offline flag holds
  the book's content key (`{ content_key }`), so a device keeps its earlier copy while
  the book is on the shelf and the new publication is not here as a whole
  (`dropUnshelved`), and the Bookshelf and the reading view open it in its place
  (`keptCopy`).
- **Marks and position on the device**: `reader.js` reads and writes through a data
  source (`window.shelfgaugeSource`: `page`, `lists`, `create`, `remove`,
  `savePosition`, `find`); the instance's source is the server as before, the hub's
  (`hub.js`) works on the device. Once all parts are in, the WASM module builds the
  book's text (`Reader.loadText`) and gives quotes, bookmark and position fingerprints
  and progress exactly as the instance's routes do, and renders the sidebar's lists
  and the search results with the instance's own templates
  (`partials/annotation_lists.html`, `partials/find_results.html`, via askama in
  `shelfgauge-wasm`; the builders `annotations::lists`, `annotations::results` and
  the label rule moved to the core for both). New records are written as the instance
  writes them (keys sorted, compact JSON; `store.canonical`, checked against
  `record_plaintexts.json`), sealed into IndexedDB and queued in an `outbox`; the
  delete form posts to `?delete=<id>` (a tombstone with `deleted_at`). A mark is
  refused unless the manifest's content key is the shelf item's.
- **Sync on the device** (`store.push`/`store.pull`, `hub.js` `Sync`): pushes soon
  after a change (a mark 1 s after it; a position when reading stops: at once when
  the page is hidden or left, also through a link with the place saved before
  (`reader.js` `settle` calls the source's `leaving()`), else with the five-minute
  round (V3 Phase A; before, 10 s after the last save); the instance pushes its queue
  every 30 s), pulls when
  the page opens, when the device comes online and every five minutes while visible,
  pushes when the page is hidden. Pulled records merge by the instance's rule (newer
  `updated_at`, ties by plaintext bytes); a pending local change that loses leaves the
  outbox; a `null` record (the book left the shelf) wins, except over a change of the
  person's own records waiting here, which goes to the hub instead; a record of this
  device's own (a personal record or the profile) that wins over a different pulled
  one goes back to the outbox and is pushed at the end of the pull (`store.localWins`:
  a client of 0.27 pushes without a base, and its late push may have replaced it). The
  person's own records and the profile go with a `base`: the pull cursor, moved only
  after its page was merged, or the record's own `seq` from a push since (a change made
  here keeps the `seq` of the record it replaces). So a refusal always means a version
  the next pull brings: `store.push` pulls, merges and pushes again (three pushes at
  most, then the record waits for the next sync); a push as the page is hidden
  (`keepalive`) is not repeated. Lists redraw when a
  pull changed records (`shelfgauge:lists` event). Opened from the shelf, a book opens
  at once at this device's position and pulls in the background (Phase 41.1,
  `opening` in `hub.js`): a newer position from another device moves the page there
  while the reader has not tapped, turned or scrolled yet, and after that shows the
  offer "Continue where you read on another device (part `<n>` of `<m>`, `<p>` %)"
  (**Continue**, a jump; ✕), gone at the next part or a screen read on; a position
  saved meanwhile waits for that pull (at most 10 s), so that the place the book
  opened at is not saved over the newer one.
- **Offline** (`templates/hub/sw.js`, served at `{base}/sw.js` with the base path,
  the hubs to read from put into each page (see "Exchange between hubs"), the list of the
  shell's files and their version — a hash over every file and the
  pages — filled in; scope = the base path): the app's pages (`/`, `/pair`,
  `/r/<id>`) are static per version and come from the versioned cache (every
  `/r/<id>` is one cached page), so pages and files are always of one version; other
  navigations (e.g. `/api/info`) pass through; the app's files are precached per
  version (old versions' caches are deleted on activation); after a hub upgrade the
  new worker waits and is switched to only from the shelf page, which then reloads,
  so a book open in that tab never mixes files of two versions (another tab loading
  a book at that very moment might; accepted); a publication's parts
  and images never change, so they are served from the cache `shelfgauge-blobs` once
  fetched; so is its manifest, at once (Phase 41.1: a book on the device never waits
  for the hub), while the hub is asked for it in the background (`revalidate`; the
  hub's expiry counts manifest fetches): a `410`, a takedown, deletes the cached
  copies and posts `{ type: "taken-down", publication }` to the open pages, whose
  reader closes the book; a network error, a `5xx` from the reverse proxy in front of
  a hub that is down, or a `404` (the hub's copy expired or was deleted, Phase 31.3)
  keep the copy. Without a copy the manifest is awaited from the network. The rest of the API is never cached (a `5xx` there is
  "unreachable" for the app, not an error). A full storage only means no offline
  copy: the worker still serves, and a book counts as kept on the device ("This
  device") only when every blob is in the cache. IndexedDB connections close on `versionchange` (a newer app in
  another tab upgrades the database) and the page reloads. Only ciphertext is
  cached. A book is downloaded as a whole through the worker before it opens and
  flagged (`offline:<publication>`; see "Books kept on the device"; the shelf shows
  no badge for it since 0.23.0); the shelf deletes the copies of books that left it;
  forgetting the pairing deletes all. `manifest.webmanifest` (standalone,
  start URL and scope = the base path) makes the reader installable; `theme.js` keeps
  `<meta name="theme-color">` at the background of the theme shown, for the phone's
  status bar. Chrome paints the installed app's navigation bar only with the
  manifest's `theme_color`, and takes a new one only when it updates the app (a day or
  more later), so it is the Dark theme's background under every theme: the bar is never
  light under a dark theme — on iOS a home
  screen app escapes Safari's 7-day eviction of unused sites; the unpaired page says
  that cleared data means pairing again. The shell answers at the base path with and
  without a trailing slash.
- **Checks**: `.debug/TESTS/hub_interop.mjs` (vectors in the browser) and
  `.debug/TESTS/hub_smoke.mjs` (a real library and hub: register, publish, pair,
  shelf, read, images, notes across parts, `?progress=`, settings, the deepest
  accepted nesting rendered in WASM, marks and positions both ways, deletions,
  resuming, search, reading with the hub down behind a proxy (502, dropped
  connections) and marks made meanwhile, cached copies deleted on removal and
  revocation,
  a book leaving the shelf, a used pairing link, a revoked device).

### Instance side (0.18.0)

`src/hub_client/` (Phase 25), the pages **My profile → Phone and devices** and
**Settings → Hub**, the book
card's shelf section and the sync worker
(`web::routes::hub`).

- **Config** `[hub]`: `url` (the hub for new accounts; `HubUrl` requires `https://`,
  `http://` only for a loopback host; normalized, no query, fragment or user info),
  `instance_name` (the name on the devices; empty: they show `@handle`; it also
  suggests the handle when the library is put on a hub, else the field starts empty),
  `sync_interval_minutes`. Only
  in `config.toml`. An account keeps the URL it was made on.
- **HTTP client**: `ureq` 3 (blocking, run on a blocking thread) with rustls + `ring`
  and the platform verifier (the OS trust store, so a hub behind a private CA works
  once the CA is installed); no redirects (a 3xx is an error: following it would
  carry the bearer token),
  connect 10 s, call 60 s. `ClientError` never carries the request URL; the
  `ureq`/`ureq_proto` log targets are always off (at `trace` they would log hub paths,
  which hold publication ids).
- **Data** (`userdata.sqlite` v5; v6 since 0.21.0, see "Libraries and accounts"): `hub_accounts` (one per profile: hub URL, public
  account id, account key, key id, device id and token, the recovery code until "I
  saved it", sync state), `hub_shelf` (books on the profile's shelf: content key,
  publication id, book key, own/other instance, state
  `uploading | published | expired | removing`), `hub_outbox` (changes to push, `STRICT`, keys of mixed type)
  filled by triggers on `annotations` and `reading_positions` for shelf books (they
  look for a waiting change themselves since v27: `OR IGNORE` in a trigger does not hold
  when an upsert fires it)
  (`book_removed` deletions are not pushed). Deleting a profile deletes its hub rows.
- **Keys and records** (`hub_client::keys`): the account key (32 random bytes) never
  leaves the instance except inside the pairing link's fragment
  (`<hub>/pair#<pairing secret>.<account key, base64url>`). Records are
  `[version u16 BE][nonce 12][AES-256-GCM ciphertext + tag]` with associated data
  `"sg-record" ‖ version ‖ kind ‖ 0x00 ‖ id`, so the hub cannot move a ciphertext to
  another record; plaintext is JSON. Record ids: `annotation` = the UUID, `position` =
  base64url HMAC-SHA256(account key, `"position"` ‖ content key), `shelf_item` = the
  same with `"shelf"` (one shelf item per book per account). Device names are sealed
  the same way (kind `device`, empty id). Interop vectors for the reader app:
  `tests/fixtures/publication/records.json` (`SHELFGAUGE_WRITE_VECTORS=1`).
- **Recovery code** (removed in 0.21.0): `SG1-` and Crockford base32 in groups of four (account id,
  account key, recovery secret, 2 checksum bytes: 132 digits); case, dashes, spaces
  and `O`/`I`/`L` tolerated. The hub gets only SHA-256 of the secret's text. The
  instance keeps the code only until the person confirms it is saved.
- **Page** (0.18–0.20; since 0.21.0 the library with its handle and the owner's
  account is created, its key changed and it is deleted on Settings → Hub, since V3
  Phase 44.1; **My profile → Phone and devices**, `/profile/devices`, pairs the owner's
  phone, lists its devices and syncs now (the hub password and the recovery code are on
  My profile since V3 Phase 56.9; their forms still post here), and
  the old `/profile/hub` redirects there with its query; Settings → Profiles invites,
  resets, signs out and removes members):
  create an account (with the invite code when the hub's `/api/info` says
  `invite`), then the recovery code (text and inline SVG QR code, `qrcode` with only
  its `svg` feature); join with a recovery code; pair a device (a one-time link shown
  once, `no-store`, never in a URL the instance serves); the device list (names opened
  with the account key; another device can be removed); leave (revokes this library's
  token on the hub, best effort, and forgets the account locally; refused while the
  recovery code waits for "I saved it", since the stored code is its only copy). Pages
  showing a secret are `no-store`; form bodies are never logged, only profile ids.
- **Shelf** (book card, "On your phone"; `web::routes::shelf`; since 0.21.0 **Read on
  phone** for admins, with upload progress from `GET /book/{id}/hub`, and **Delete for
  everyone**, which deletes the publication for every member): **Open on phone**
  builds the publication (DRM refused), checks the hub's format range and
  `max_blob_bytes`, seals it under a fresh book key and publication id, puts the book
  on the shelf (`uploading`), uploads the blobs with the manifest last (a device never
  sees a publication with missing parts), then marks it `published` and queues the
  shelf item, the book's annotations and its position. A failed upload deletes the
  partial copy and restores the shelf entry. **Remove from shelf** marks it
  `removing`, deletes the publication, pushes deletions of its records (a book off the
  shelf pushes `data: null` for its shelf item, annotations and position) and forgets
  the entry; if the hub is unreachable it stays `removing` for the next sync.
  Publications this library made that the hub no longer lists become `expired`
  (checked when the hub page loads, and by the sync worker); **Publish again** uses a
  new id and book key and deletes the old copy. The book link `<hub>/r/<id>` (with a
  QR code) opens only on paired devices.
- **Records** (`hub_client::records`, JSON with sorted keys): `shelf_item`
  (publication id, book key, content key, title, authors, instance, kind,
  format version, `updated_at`), `annotation` (the §10 row without the local book id
  hint and `anchor_lost`; `deleted_at` for a deletion by the person), `position` (block, offset, suffix, progress per mille,
  `updated_at`, `finished_at`: the finished mark, `null` if none; 0.23.0). Binary
  values are base64url. A `position` without the `finished_at` key (a 0.22 client)
  keeps the library's mark in a merge, and for a new row (and in the reader) counts
  as finished at its `updated_at` when its progress is 1000 (the old mark).
- **Push** (`hub_client::sync::push`): batches of 200 outbox entries; the user-data
  lock is never held during a hub call; an entry leaves the outbox only if its record
  reads the same after the push (a change made meanwhile stays queued). Personal
  records carry a `base`, the cursor (`last_seq`) read with them; the cursor passes the
  library's own pushes as long as their numbers follow it without a gap (`skip_own`),
  so saves in a row are not refused. A refused entry stays queued and holds up no
  other; `sync_once` pulls, merges and pushes again (three pushes at most), and a push
  between the full rounds that was refused starts a full sync. Signing in on this
  computer resets the cursor: the person's records pulled before were never opened.
  Records sealed larger than 1 MiB stay local (logged as a count). For a book on the shelf, a missing
  annotation or position (its book removed from the library, a purged row) is never
  pushed as a deletion, so a rescan with a drive unmounted keeps the marks on the
  devices; for a book off the shelf every queued record is a deletion. A second
  **Open on phone** while the book uploads (or on a published book) changes nothing
  (an in-memory set of books being published). The JSON shapes are pinned by
  `tests/fixtures/publication/record_plaintexts.json`.
- **Pull and merge** (`hub_client::merge`): records after the profile's `last_seq`,
  500 per page, each page merged in one transaction with the cursor. Per record the
  newer `updated_at` wins (a tombstone, `deleted_at`, like any change); on equal times
  the bytewise larger plaintext wins (the reader app must use the same rule). A winning
  record is written and its outbox entry dropped (no echo); the echo of the library's
  own push changes nothing. Off the shelf, the queued deletion of a mark stays when the
  mark's newer version is merged. A client of 0.27 pushes without a `base`, so its older
  version pushed late can still replace a newer one on the hub: a local annotation or position that wins over a different pulled
  one goes back to the outbox (`merge::push_again`, only while its book is on the hub
  shelf, never for an echo, a `null` record or one that does not open), so all
  clients converge at the next sync of the one holding the newer version (V3 Phase
  53.5). Records are checked before use:
  sealed under the account key at their place, ids matching (`shelf_id`,
  `position_id`, the annotation's own id), another profile's annotation id is never
  written. A `null` annotation or position on the hub (the book left the shelf) never
  touches local data; a `null` shelf item not older than the local entry (a member
  removed the book from the Bookshelf on a phone, 0.23.0) starts this library's own
  removal: the entry becomes `removing` and the book is queued, and the same sync
  round (a `removing` pass after the pull) deletes this library's publication on the
  hub and pushes the marks and the position as deletions there; the library keeps
  them, so the book comes back with them when it is published again. (Each profile's
  shelf entry has its own publication: the removal never touches another member's
  copy.) Records of books this library lacks are stored with
  book id 0 and attach when the book appears (§10); the cleanup after a scan never
  marks the marks of a book on a hub shelf as removed, so they wait as long as the
  book is on the shelf. Ties compare the plaintext bytes as pushed or stored, never a
  re-serialization: the reader app must keep the bytes it received and produce the
  instance's form (`record_plaintexts.json`). A pulled shelf item of another
  instance is an entry with `own = 0` ("from `<instance>`" on the card).
- **Worker** (`web::hub_sync`, started by `serve`): one task; every 30 s it pushes
  profiles with queued changes; every `sync_interval_minutes` (and at start) a full
  sync (`sync::sync_once`: push, finish `removing` entries, pull and merge, finish the
  removals the pull started, expiry),
  recorded in `hub_accounts.synced_at` / `sync_error`; failures back off doubling up to
  an hour (an unauthorized token: an hour). Pulled annotations rewrite the books'
  Markdown export. **Sync now** on the hub page runs the same full sync. Logs counts
  and profile ids only.
- **Tests**: `tests/hub_client.rs` (a real hub on a loopback port, helpers in
  `tests/common/hub.rs`) and `tests/logging.rs`
  (`hub_account_secrets_are_never_logged_by_the_library`).

**DRM** (implemented for EPUB in 0.8.0): DRM-free books,
including purchased ones with a watermark, are ordinary books and watermarks are never
removed; EPUB font obfuscation is not DRM (embedded fonts are not used anyway).
DRM-encrypted books (Adobe ADEPT, Readium LCP, FairPlay, Kindle) are never decrypted:
the parser detects them (EPUB: `META-INF/encryption.xml` with algorithms other than font
obfuscation — `rights.xml` then names Adobe ADEPT —, `license.lcpl`, `sinf.xml`), indexes
the readable metadata and gives them a separate "Protected by DRM" status (`protected`,
with the scheme in `books.drm`) — not a parse error, never parsed again, never opened
in the reader (content loading refuses them before reading the file), never published.

**Order of new formats**: EPUB (0.8.0, done) comes before the hub. The hub turns `BookContent`
into a versioned wire format, so the model must be extended for EPUB (lists, `pre`,
rules, sections from the navigation document and headings, inline EPUB3 footnotes)
while a change still costs only a `PARSER_VERSION` bump. FB2 block numbering stays
unchanged (its golden test must not change). TXT and `.fbz` followed in 0.9.0, HTML
(opt-in) followed in 0.10.0; no other formats (decided 2026-10-15). Images of HTML books
(sibling files) need a container-layer extension and come later.

### People and the library: no owner (V3 Phase 53.4, 0.28.0)

This replaces the owner described in the sections above (profiles, Phase 30, Phase
42 and the library's recovery code); those sections tell what each phase built.

- **Profiles** are `reader` or `admin`. Profile 1 (`ProfileId::FIRST`) is an ordinary
  admin. `profiles::store::is_last_admin` keeps one local admin
  (`ProfileError::LastAdmin`): the last one is never deleted or made a reader, on the
  page, by `shelfgauge profiles remove` or `set-role`. The page and the session no
  longer assume profile 1 exists: with one local profile it is
  `store::first_local`.
- **This computer is a person's device** (`hub_accounts.on_this_computer`,
  `device_id`, `device_token`; `userdata.sqlite` v26). The computer then holds the
  person's personal key (`store::personal_key_here`, never made for anyone else). The
  outbox triggers queue only their marks. Their personal records are pushed by the
  device's token (`sync::push_records`), and the deliveries, keys and requests by the
  library's token. Everyone else's marks stay on the computer, and their sealed
  records go to `backup.sqlite`.
  - **Sign in on this computer** (`web::routes::hub_here`) is a sign-in like the
    reader's: prelogin, Argon2id here, `/api/login`, the bundle opened with the
    wrapping key, and the newest personal key kept. If the bundle has no personal key
    yet, a fresh one is added to it. A pairing link from **Add a device**
    (`/api/pair` and the payload under the one-time key) serves an account without a
    password.
  - While it holds the device, the page pairs a phone (`/api/pairings` with the
    device token), lists and removes devices, and sets the name (`/api/name`), the
    password (`/api/password/first`, `/api/password`) and the person's recovery code
    (`/api/recovery`). The current password is asked whenever the account has one.
  - **This computer is no longer my device** removes the device on the hub and
    clears the token, the key and the queued personal records (`store::clear_here`).
    A device token the hub refuses does the same at the next round
    (`sync::signed_out`). The library's token is never touched by it.
  - Each round (`sync::ready_here`) makes one request with the device's token every
    6 hours (`KEEP_ALIVE`): the hub expires a member account none of whose devices
    was seen, and the library's token keeps none alive.
- **Registration**: `POST /api/libraries` takes `first_device`. `true` makes the
  registering admin's account (a member account without a password) and a device for
  the computer (its token in the answer, the library's first use not marked);
  `false` makes no account; absent is a 0.27 library, which gets its owner account
  as before. Settings → Hub sends `true` while **This computer is my device** is
  ticked.
- **The former owner** (V26 marks it `on_this_computer` and `hub_owner`): at each round
  until it is done, the library pairs the computer as a device of the owner account
  (a pairing by the library's token, redeemed here), then
  `POST /api/library/owner/release` turns it into an ordinary account (idempotent).
  A step that fails (the device limit, the hub away) holds up nothing: meanwhile the
  library's token still writes for it.
- **The hub** keeps the `owner/*` routes and the owner rule of `may_write` for one
  release, for libraries not updated yet. A device of an account without a password
  may remove the account's other devices without one (`DELETE /api/devices/{id}`).
- **The library's recovery code** restores nobody's personal key or device. The
  vault's `hub_accounts` columns are the account id, key, name and creation time
  (checked by a test: no device token, personal key or choice). If the restored
  profiles hold no admin, the first profile stays one. `hub_library.owner_key_missing`
  and `restored_at` are gone with **Bring my notes back** and **Start my notes anew**.
- **The admin log** (`profiles::admin_log`, table `admin_log`): role changes, deleted
  profiles, the library's recovery code and restores, **This computer is my
  device** on and off, **Allow books** and changes of the trusted
  libraries and of the Automatic mode (V3 Phase 56.4), with who did it and a detail that is never a code, a key or a
  password. It is kept 365 days and shown on Dashboard → Recent actions (the last 5, then the last 50) and by
  `shelfgauge profiles log`.
- **Export**: every profile's files are in `annotations/profiles/<name> (<id>)/`.
  `export_moves` moves the first profile's generated root files there once
  (`attach::move_old_exports`, at start and at an export).

### The hub optional; a copy of the library (V3 Phase 53.4, 0.28.0)

- **The hub stays optional** (V3 S38). The hub sync worker (`web::hub_sync`) reads
  `[hub] url` at every round and at every turn of its request watcher. With the URL
  empty it makes no call, even with a registration stored in `userdata.sqlite` (the
  address taken out of `config.toml` by hand). Every `HubClient` call is counted
  (`hub_client::calls_made`). `tests/hub_optional.rs` serves every page of a library
  without a hub (the admin pages, the reader, search, notes and the export), runs a
  round, makes a copy, and checks that the count stays 0. It is a test binary of its
  own, because the count is per process.
- **A copy of the library** (`crate::copy`; `shelfgauge copy [PATH] [--to FILE]`,
  `--check FILE`; **Make a copy of the library** on Settings → Server, admins on this
  computer only):
  - It is one `.zip` of `.shelfgauge/` with entries under `.shelfgauge/`, so it is
    restored by unpacking it into the folder with the books.
  - It leaves out the `content`, `covers`, `cache` and `tmp` folders, SQLite's side
    files and `.zip` files.
  - Each `*.db` and `*.sqlite` goes in through `VACUUM INTO` a scratch file beside the
    archive, so the copy is whole while the library writes.
  - By default it is written beside the library's folder (never inside it, where the
    scanner would read it) as `shelfgauge-<folder>-<date>.zip`, with `-2`, `-3`, ...
    added if the name is taken. An existing file is never overwritten.
  - It is not encrypted and holds the library's hub token and keys, and the personal
    keys of the people who made the computer their device. The page and the command
    say so.

### Book files (0.19.0)

A publication in one file (decisions in `.debug/docs/sg-v2devplan.md`, Phase 27):

- **Container** (`shelfgauge_core::publication::container`): a zip of stored entries
  in a fixed order — `mimetype` (no extra field, so the type is at byte 38), `sg.json`,
  the sealed blobs at their hub paths — without extra fields, comments, data
  descriptors or zip64. The reader is strict and needs only the first 69 bytes (an
  EPUB is "not a book file" there), the 22-byte end record and the central directory;
  entries follow each other without gaps, so their data is found by offset (the
  browser slices the `File`, a large file never sits in WASM memory). Written with the
  `zip` crate, with a fixed time and system so the bytes do not depend on the platform.
- **Container version 2** (0.21.0): `sg.json` names the library, the key scope and
  `key_id` instead of carrying the book key (the manifest's header has it, sealed under
  the library key), so a file opens on every member's device; the snapshot is applied
  only to the account named in `account`. Version 1 files are refused ("made by an
  older shelfgauge").
- **`sg.json`** (version 1, `src/hub_client/book_file.rs`): container and blob format versions,
  publication id, account id, key id, the book key sealed as a record of kind
  `file_key` (id = publication id) under the account key, and a snapshot of the book's
  `shelf_item`, `annotation` and `position` records sealed as they are pushed. No new
  cryptography: the record layout of the hub client.
- **Every export is a new publication** (an id is never reused for another build, as
  the reader split may have changed). A book not on the shelf goes on it as a `file`
  item (`hub_shelf.kind`), which points to the newest file; an uploaded book's shelf
  item stays the upload. `file` items never expire, nothing is deleted on the hub for
  them, and "Open on phone" on one uploads a new publication. Export needs a hub
  account but no connection: the shelf item and records go out with the next push.
- **On the device** (`assets/hub/bookfile.js`): checks in this order before anything
  is decrypted — container (WASM), `sg.json` versions, account id ("belongs to another
  account"), key id —, then opens the book key and the manifest and keeps the sealed
  copy (IndexedDB `copies` and `files`, schema 3; `navigator.storage.persist()` is
  asked). The snapshot is merged by the pull rule without being pushed; a record known
  as deleted is not revived unless the book goes back on the shelf with the file
  (opening a file is putting the book on the shelf: the device seals and pushes a
  `file` shelf item naming the exporting library, which keeps it as its own). The
  shelf matches copies by content key: a book with a copy opens it, a `file` item
  without one asks for the file. One copy per book: opening another file of the same
  book replaces it. Removing the book from the shelf deletes the copy.
- **Entry points**: "Open file" (a button in the Bookshelf's top bar) and drag and drop on the shelf; `/open` with
  `file_handlers` + `launchQueue` (installed app on desktop Chromium); `share_target`
  `POST /share`, which the Service Worker answers (the file kept in the cache
  `shelfgauge-shared`, `303` to `/open?shared=1`); without a worker the hub answers
  `303` to `/?shared=lost` without reading the body. `.sgb` is accepted on opening;
  files are always written as `.sgbook`.

### The library's catalog: Explore, the Showcase (0.22.0)

Members browse and search a catalog of their library's books on the phone and get
any of them with one tap (decisions in `.debug/docs/sg-v2devplan.md`, Phase 31). The
users see it as **Explore** (the reader's tab; called the Showcase until 0.24.0) and
the folder checkbox **Show to members** ("Show in Explore" until 0.27.0: Explore in the
library's own pages has every folder); the code, the routes and this section keep the name
Showcase (`showcase`). The
LAN storefront planned before went to "After V2": one catalog on the hub serves home
and away, and the circles of libraries later.

- **Showcase marks** (`hub_client::showcase`, `userdata.sqlite` v7
  `showcase_folders`): folders an admin opened, by path (`dir` or a zip archive with a
  directory inside it), closed by default, open recursively; a sub-folder keeps its
  own mark under an open parent; a renamed folder is closed and its mark reported
  (`missing_marks`; the root folder page offers **Forget**). Set by a checkbox the
  page's script adds to every folder row of the sidebar's folder mode (`GET`/
  `POST /showcase`, admins, only while the library is on a hub; the sidebar is rendered
  without the profile, so the rows are decorated client-side, also lazily loaded
  levels) and by a form on the folder page. Kept when the library leaves the hub.
- **Format** (`shelfgauge_core::catalog`, `CATALOG_FORMAT_VERSION = 3` since 0.26.0,
  which added the index's optional contact window; 2 is skipped so a catalog blob
  never has a publication blob's version, and 1 is not read, a V3 hub never held one;
  vectors in `tests/fixtures/catalog/`): blobs `index`, `c/<n>` and `t/<cover id>` sealed as
  publication blobs (postcard, raw deflate, padding, AES-256-GCM, the same envelope)
  with their own versions and associated data
  `"sg-catalog" ‖ 0 ‖ version ‖ library id ‖ path ‖ 0 ‖ header`, so no catalog blob passes for a publication blob or for
  another place. The index's plaintext header (`CatalogHeader`, the scope fields of
  `KeyHeader`) carries a random catalog key sealed as a record of kind `catalog_key`
  under the library key; a new library key generation means a new catalog key and a
  full upload. Entries take OPDS 2.0's field names (`title`, `sort_as`, `author`,
  `series` with `position`, `subject`, `language`, `published`, `description` cut to
  300 characters at a word, plus format, size, `added`, the publication when already
  on the hub, an opaque cover id). A book's id is SHA-256 of its content key (the one
  publications are matched by), first 16 bytes; its chunk HMAC(catalog key, id)
  modulo a power of two that gives 500–1000 entries per chunk and changes only when
  the entries double or halve (`chunk_count` with the previous count). The index has
  the generation (`max(last + 1, Unix ms)`, so it grows even after the library lost
  its state), the entry count and each chunk's SHA-256 and length; a device refuses an
  index older than the one it keeps and checks each chunk against the index.
- **Folding and search** (`shelfgauge_core::fold`, `catalog::Catalog`):
  `fold_for_search` and `normalize_key` moved from `storage` unchanged (`books_fts`
  stays valid); `fold_full` does on the device what SQLite's
  `unicode61 remove_diacritics 2` adds (NFC first, lowercase, Latin diacritics, `ё` → `е`, `й`
  kept). Every query word must begin a word of the title, an author, a series or a
  genre name (the FB2 genre table moved into the core: `format::genres`); title hits
  first. Lists of authors, series (by position), genres, books of each, recent and all.
  Sorting goes through one `&dyn Fn` comparator and there are no B-trees in it: each
  instantiation is large in the WebAssembly module.
- **Hub** (schema v5 `catalog_blobs` in `hub.sqlite`, not files: small, deleted with
  their library by the cascade, counted in `hub_bytes` by triggers and in the
  library's `max_bytes`; never expiring): `PUT`/`DELETE /api/catalog/{*path}` by the
  library token (at most 4 MiB, a catalog envelope of a supported version), `GET` by
  it and its accounts' devices, `GET /api/catalog` (the library's listing),
  `GET /api/library/pending` (per account the highest `seq` of its request records,
  a `mark` of that list, and since V3 Phase 56.2 `state`, a mark of what the operator
  did to the library: its suspension and newest notice; it ends no held call, is told
  when the call ends, and another one makes the library ask `GET /api/library/state`
  once; absent before 0.28.0), record kinds `book_request` and `cover_request`,
  `catalog_formats` in `/api/info`.
- **Held calls** (0.25.0, Phase 31.7; `hub::held`): `GET /api/library/pending?wait=25&seen=<mark>`
  holds the answer while its `mark` (the first 16 bytes of the SHA-256 of the
  `(id, seq)` list, hex) is still `seen`, until a device of the library pushes a
  request record or 25 s pass; `GET /api/sync?since=N&wait=25` holds while the
  account has nothing after `N`, until any push to it. A wake is an in-memory hint
  (a `watch` channel per library or account, taken before the database is read and
  signalled after the push commits); the answer is read from the database as without
  waiting, and nothing is read while held (since Phase A a re-poll with nothing new
  does not read before it waits either: "The hub's capacity" above). At most 2 held
  calls per token and `max_held_calls` on the hub (4096 before Phase A, `auto` since;
  over a cap: answered at once); a held call counts once in the token's
  bucket; the shutdown signal answers them all (a restart does not wait 25 s);
  `wait_max` in `/api/info` names the hold; the trace does not log the held time as
  a slow request. A hub restart loses nothing: the mark is stateless.
- **Library** (`hub_client::catalog_sync`, `requests`; `userdata.sqlite` v8): the
  catalog is built from the books on the Showcase (readable ones, one entry per
  content; five queries for any number of books), changed chunks uploaded first
  (each hash kept after its upload, so an interrupted upload resumes), then the index,
  then what the hub's listing has beyond it is deleted. Rebuilt at the next tick after
  a Showcase change, a publication or a scan, and at every full round. Requests are
  kept from the pull in the cursor's transaction (`hub_requests`), so none is lost
  when serving fails. Every 30 s the library asks `pending` and pulls only the
  accounts ahead of their cursor; with a hub that names `wait_max` (0.25), a watcher
  task holds `pending` open in a loop and wakes the worker (a `Notify`; the worker
  waits for its tick or the wake, so serving stays in one task) when an account's
  request records moved past its cursor: a request is served within seconds. A check
  answered at once with nothing new waits a tick (the watcher never spins). The
  catalog build is cached (`showcase_built`) while the index's scan generation, the
  catalog epoch (`mark_catalog_dirty` counts), the Showcase marks themselves and the
  catalog key are what it was made from; cover requests are served before book
  requests. A `book_request` is served only if the book is on
  the Showcase *now* (a member's catalog may be stale, and anyone with the library key
  can name any book id), or (Phase 31.6) it is on the requesting account's own shelf
  as an upload, published or expired (`hub_shelf`: the admin's earlier **Read on
  phone**, also from a closed folder; another account's shelf does not count; an
  entry a device wrote, a book opened by a link, only for a content key this library
  itself uploaded for some account, which every member could open). A shelf entry
  still marked published is checked against the hub's listing first and marked
  expired when its copy is gone, so a copy expired since the last full round, or a
  link's copy, is sent again. The
  book is published to that account as **Read on phone** does (one
  publication per requester), the request deleted; otherwise refused with a reason
  and an `updated_at` later than the request's, so it wins the devices' merge. A
  `cover_request` gets JPEG thumbnails 120 px wide (the `image` crate, decoding
  limits, only covers of books on the Showcase), deleted with their book's leaving.
  **Thumbnails ahead** (0.25.0, Phase 31.7): after the requests at each tick (not
  at a watcher's wake, so a burst of requests keeps the token's rate) the worker
  uploads up to 100 thumbnails the hub lacks (`built.covers` minus
  `hub_catalog_covers`, `userdata.sqlite` v10 noting each one's sealed size), in the
  Explore page's first order (Recent: newest `added`, then title), 4 at a time, until
  5 000 thumbnails or 5 % of `quotas.max_bytes` of `/api/info` (the lower; those made
  on request counted, which the cap does not bound). The hub's `quota` answer stops
  the pass until the next full round; an unreachable hub or a `429` backs off.
- **Reader** (`assets/hub/showcase.js`, `/showcase`; the shelf and the Showcase share
  the page tabs Bookshelf | Explore, `pageTabs` in `hub.js`, the library's `.modes`
  switch, with only Bookshelf on all shelves at once): the catalog kept per account in
  IndexedDB (account database v2, store `catalog`), only changed chunks fetched, the
  WASM `LibraryCatalog` checks and searches; a chunk that does not match its index
  means the library is uploading: the kept catalog stays. Views in the library's
  markup (`.books`, `.authors`, `.book-card`, `.facts`, `.pager`). **Get this book**
  writes a `book_request` record; while one waits (or thumbnails asked for, up to
  3 minutes) the page holds `GET /api/sync?wait=25` open (`store.awaitChange`), let
  go of while hidden, and syncs on a change (every 15 s with a hub that answers at
  once);
  **Open** for a book on the shelf or already on the hub; **Download book file** makes
  the `.sgbook` on the device (`bookfile.writeBookFile`, the instance's bytes for the
  same entries); thumbnails asked for when a card is shown, kept on the device.
- **Online** (0.22.0, Phase 31.1): the library's 30 s check carries `online=1` while
  `[hub] show_online` is on; the hub keeps that time per library in memory only,
  rounded down to the minute (forgotten without the flag and at a restart), and
  answers it to the library's devices as `library_online_at` in `GET /api/account`.
  The reader shows "online" for a check less than 150 s old, else when it last was,
  and the Showcase's date from the index's generation.
- **Receipts, the contact window, one session** (0.26.0, V3 Phase 45; decisions in
  `.debug/docs/sg-v3devplan.md`). The `book_request` record is the request's
  receipt: `pending` (the device) → `seen` (the library, when it takes the request up:
  one push per account of its requests still pending, `updated_at` later than the
  request's, kept in `hub_requests` as seen so none is marked twice) → deleted when
  served (the `delivery` on the shelf) or `refused` with its reason (`closed`, `drm`,
  `quota`, `too-large`, `missing`, `failed`). The library pulls back its own `seen`;
  a request kept as `seen` is still open and served (`BookRequest::is_open`), and
  the reader neither asks again for it nor shows it as answered (`isOpenRequest`).
  No "fetched by the device" receipt (strict first: nothing would show it). The
  **contact window** (`hub_client::presence`, concept decision 7): one row per UTC
  hour in which the computer reached its hub (`hub_presence`, `userdata.sqlite` v17,
  noted by the watcher's held check and the full round, once per hour, kept for
  `[hub] window_weeks`, forgotten with the library's hub data); the window holds the
  hours of the week (`hour_of_week`, 0: Monday 00:00 UTC) online in at least
  `window_share` percent of the weeks observed since the first hour noted, *always*
  at `window_always` percent of all hours; nothing before 7 days of history, nothing
  with `show_online` off. It goes into the sealed index (`Index::window`,
  `ContactWindow`: 168 bits and `always`), which is uploaded again when the window
  changes (the index identity includes it); the reader keeps it with the index and
  says "usually online 19:00–23:00" (today, tomorrow or a weekday, in local time,
  "at any time" when always) next to the last time online and in a waiting request's
  line. V17 also forgets the uploaded chunk and thumbnail hashes, so every catalog
  blob is sealed again at format 3. **One session**: the worker's round serves the
  members' requests (the pending check's pull, then `serve_requests`) before the
  accounts' full syncs (each ending with its expired copies), serves again, then
  uploads the catalog (so it names the publications just made) and the thumbnails
  ahead; the admin's **Sync** keeps the same order. A V3 hub keeps catalogs, so the
  pull no longer waits for a first catalog upload. "More is waiting" is the pull's
  paging; the hub got nothing new.
- **What the hub learns**: the number, sizes and change times of a library's catalog
  blobs, which thumbnail ids are fetched (opaque, per catalog key), and that and when
  an account wrote a request record; never titles, queries, which book or cover was
  asked for, nor whether a request was served. From 0.26.0 (Phase 45) also when the
  library marked an account's requests as seen (a write of the library into the
  account, as the held call it follows already shows); the contact window is inside
  the sealed index, so the hub does not learn it (only that the index changed).

## Crates (0.17.0)

The repository is a Cargo workspace of three crates with one version
(`[workspace.package]` in the root `Cargo.toml`); the first two are published together:

- **`shelfgauge`** (the root package): the library and the binary — parsers,
  containers, scanner, storage, caches, profiles, the web server, the CLI.
  `cargo install shelfgauge` installs it as before.
- **`shelfgauge-core`** (`crates/shelfgauge-core/`): what runs both on the server and on
  a reading device — `format::model` (the book model and block numbering),
  `format::genres` (FB2 genre names, 0.22.0), `config::{ReaderConfig, SplitMode}`,
  `render::{split, html, outline}`, `annotations::{text, anchor, find}`, `publication`
  (the publication format's types and decoding), `catalog` and `fold` (the library's
  catalog with its search and the folding of text, 0.22.0), `address` and `password`
  (0.21.0), `keys`, `recovery` and `personal_export` (the sealed records, key slots and
  the recovery code, V3 Phases 42–43), and `crypto` (V3 Phase 47, for 0.27.0: HPKE of
  RFC 9180 with DHKEM(X25519, HKDF-SHA256) and AES-256-GCM, Base mode to a seal key and
  Auth mode for letters, Ed25519 signatures; one key type per use, each derived from
  its seed by kind, a label per use in `info`, the interop vectors in
  `tests/fixtures/crypto/`), and `card` (V3 Phase 48: a library's key sets, signed key
  changes, the card, pins and the verdict of a look-up), and `mailbox` (V3 Phase 49:
  the kinds of a library's mailbox and the context that binds a record to its
  library, stamped sender and id), and `access` (V3 Phase 50: requests for a catalog,
  answers and grants, messages under a grant key, the token hash; Phase 51: audience
  key generations in grants and `audience_key` messages; the catalog's `Scope` and
  `ScopedPath` for the audience catalog under `a/`; Phase 52: book requests, `receipt`
  and `lent_book` messages, the publication's `audience` scope), and `mail` (V3 Phase 53:
  the mail key from the personal key, the letter and its sealing), and `group` (V3
  Phase 53.1: a letter's `group` field with the starter's list, the marks, the
  group's secret and the pass, interop vector `tests/fixtures/mail/group.json`). It
  does no IO, parses no
  book files and takes no randomness: keys, seeds, nonces and salts come from the
  caller (`getrandom` in the library, `crypto.getRandomValues` in the reader); its
  dependencies are `postcard`, `serde`, `serde_json`, `thiserror`, `tracing`,
  `argon2`, `aes-gcm`, `hmac`, `sha2`, `hpke`, `ed25519-dalek`, `zeroize`, `base64`,
  `qrcode` and `unicode-normalization`, and it builds for `wasm32-unknown-unknown`
  (checked in CI). Code that must render or count text exactly
  as the reader does belongs here; anything that touches files, SQLite, Tokio or a
  parser library does not.
- **`shelfgauge-wasm`** (`crates/shelfgauge-wasm/`, `publish = false`, for 0.18.0): the
  hub reader app's bindings of the core (`wasm-bindgen`, pinned exactly). It decodes a
  publication's manifest and parts (plaintext: the app decrypts and inflates them in
  JS) and renders parts and the contents with the core's renderer; the JS boundary
  carries bytes, strings and JSON strings only. Rendered on the device, other parts
  are `?part=<n>#b<id>` links of the same page, and images have no `src` but a
  `data-image` id (`ReaderLinks::image` returning an empty URL), for the app to fill
  in `blob:` URLs. `scripts/build-wasm.sh` builds it (profile `wasm`: `release` with
  `opt-level = "s"`, no `wasm-opt`) and runs `wasm-bindgen --target web` into
  `assets/hub/pkg/`, which is **committed** and embedded with the hub's assets, so
  `cargo build` and `cargo install` need neither the `wasm32` target nor the CLI. The
  output is reproducible (the sidebar's templates are copied into the staged build
  too, so a change to `partials/annotation_lists.html` or `partials/find_results.html`
  needs a rebuild as well): the script pins the Rust and `wasm-bindgen` versions,
  remaps the checkout, Cargo home and sysroot paths out of panic messages, and builds
  from a copy of the two crates (`target/wasm-stage/`) whose version has no `+BUILD`
  (the version enters symbol hashes and thus the module's layout, so a build number
  bump would otherwise change it); CI's
  `wasm` job (same pinned toolchain) rebuilds it and fails on any difference. A new
  `MAJOR.MINOR.PATCH` changes the module: bump the version, run `cargo build` (it
  updates `Cargo.lock`, which the script checks), then `scripts/build-wasm.sh`, and
  commit `assets/hub/pkg/` with the release. Natively
  it is a plain library: `tests/publication.rs` checks that it renders every part
  exactly as the server.

`shelfgauge` re-exports these modules at their old paths (`shelfgauge::format::model`,
`shelfgauge::render::{split, html, outline}`, `shelfgauge::annotations::{text, anchor, find}`,
`shelfgauge::config::{ReaderConfig, SplitMode}`), so code and tests use one path for
both. The app depends on the core with `path` and an exact `version = "=X.Y.Z"` (one
line in `[workspace.dependencies]`; Cargo refuses to build while it differs from the
workspace version). The release workflow publishes the crates one by one, the core first,
skipping a version crates.io already has and waiting for each in the index before the
next (the index can lag far longer than Cargo's own one-minute wait).
The core's tracing targets are `shelfgauge_core::…`, which the `shelfgauge=…` log
filters cover by prefix.

## Planned tech stack

| Concern | Choice |
|---|---|
| Language / runtime | Rust (edition 2024), Tokio |
| Web framework | axum |
| Templates | askama |
| Static assets | embedded in the binary (`rust-embed`, also in debug builds) |
| Database | rusqlite (SQLite, WAL) + FTS5 |
| DB access from async | read pool (`r2d2_sqlite`) + `spawn_blocking` |
| Config | serde + toml |
| XML parsing (FB2, EPUB) | roxmltree (read-only DOM) |
| HTML parsing | html5ever + own arena DOM, serialized to XHTML for roxmltree |
| Encoding detection | encoding_rs (+ chardetng fallback; FB2, TXT) |
| Directory walking | walkdir + ignore |
| Archives | `zip` crate (`.zip` libraries, EPUB containers, `.fbz`) |
| Parallel parsing | rayon |
| Logging | tracing + tracing-subscriber (text or JSON on stderr) |

## Out of scope for v1

The V2 hub (above), deduplication across the library (duplicates are only reported),
RAR/other archive formats, nested archives, multi-root libraries, text statistics across
the library (word or page counts would need every book parsed).
