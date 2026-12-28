//! Reading-mode tests: parts, deep links, images, the content cache and error pages,
//! on a scanned temporary library.

mod common;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use shelfgauge::config::{Config, ReaderConfig, SplitMode};
use shelfgauge::container::ReadLimits;
use shelfgauge::format::fb2::Fb2Parser;
use shelfgauge::format::{BookParser, Registry, run_with_parser_stack};
use shelfgauge::library::Library;
use shelfgauge::scanner::{BackgroundScan, ScanProgress, Scanner};
use shelfgauge::storage::books::{all_books, book_by_id};
use shelfgauge::storage::{open_read_pool, open_writer};
use shelfgauge::web::{self, AppState};
use tower::ServiceExt;

const FULL: &[u8] = include_bytes!("fixtures/fb2/full.fb2");

/// A 1×1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn fb2(title: &str, body: &str, binaries: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook xmlns:l="http://www.w3.org/1999/xlink"><description><title-info>
<author><last-name>Тестов</last-name></author><book-title>{title}</book-title><lang>ru</lang>
</title-info></description><body>{body}</body>{binaries}</FictionBook>"#
    )
    .into_bytes()
}

/// Three chapters of a few paragraphs each.
fn chapters() -> Vec<u8> {
    let body: String = (1..=3)
        .map(|n| {
            format!(
                "<section><title><p>Chapter {n}</p></title>{}</section>",
                (1..=4)
                    .map(|i| format!("<p>Chapter {n}, paragraph {i}: {}</p>", "text ".repeat(20)))
                    .collect::<String>()
            )
        })
        .collect();
    fb2("Chapters", &body, "")
}

struct TestLibrary {
    dir: tempfile::TempDir,
    library: Library,
}

impl TestLibrary {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let lib = Self { dir, library };
        lib.write("full.fb2", FULL);
        lib.write("chapters.fb2", &chapters());
        let mut zip =
            zip::ZipWriter::new(std::fs::File::create(lib.dir.path().join("archive.zip")).unwrap());
        zip.start_file("inner/full.fb2", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(FULL).unwrap();
        zip.finish().unwrap();
        lib.write(
            "images.fb2",
            &fb2(
                "Images",
                r##"<section><p>Pictures</p>
                <image l:href="#a/b #1?.png" alt="odd id"/>
                <image l:href="#evil.svg"/>
                <p><a l:href="javascript:alert(1)">bad link</a> &lt;script&gt;alert(2)&lt;/script&gt;</p>
                </section>"##,
                &format!(
                    r#"<binary id="a/b #1?.png" content-type="image/png">{PNG}</binary>
                    <binary id="evil.svg" content-type="image/svg+xml">{}</binary>"#,
                    "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciPjxzY3JpcHQ+YWxlcnQoMSk8L3NjcmlwdD48L3N2Zz4="
                ),
            ),
        );
        // Nesting close to the parser's limit (256 XML levels).
        let deep = format!(
            "{}<p>Deep text</p>{}",
            "<section>".repeat(240),
            "</section>".repeat(240)
        );
        lib.write("deep.fb2", &fb2("Deep", &deep, ""));
        lib.write(
            "broken.fb2",
            b"<FictionBook><body a=1></body></FictionBook>",
        );
        lib.write("gone.fb2", &chapters());
        lib.scan();
        std::fs::remove_file(lib.dir.path().join("gone.fb2")).unwrap();
        lib.scan();
        lib
    }

    fn write(&self, path: &str, data: &[u8]) {
        std::fs::write(self.dir.path().join(path), data).unwrap();
    }

    fn scan(&self) {
        let mut conn = open_writer(&self.library.db_path()).unwrap();
        let registry = Registry::with_builtin_formats();
        Scanner {
            library: &self.library,
            exclude: &[],
            registry: &registry,
            reread: false,
            limits: ReadLimits::default(),
            threads: 2,
            progress: &ScanProgress::default(),
            cancel: &AtomicBool::new(false),
        }
        .run(&mut conn)
        .unwrap();
    }

    /// The id of the live book whose file (or archive) is `path`.
    fn id_of(&self, path: &str) -> i64 {
        let conn = open_writer(&self.library.db_path()).unwrap();
        all_books(&conn)
            .unwrap()
            .into_iter()
            .map(|b| book_by_id(&conn, b.id).unwrap().unwrap())
            .filter(|b| b.container_path == path)
            .map(|b| b.id)
            .next_back()
            .unwrap_or_else(|| panic!("no book at {path}"))
    }

    fn server(&self, base_path: &str, reader: ReaderConfig) -> Server {
        let mut config = Config::default();
        config.server.base_path = base_path.to_owned();
        config.reader = reader;
        config.validate().unwrap();
        let pool = open_read_pool(&self.library.db_path(), 2).unwrap();
        let scan = Arc::new(BackgroundScan::new(self.library.clone(), Vec::new()));
        let state = AppState::new(self.library.clone(), &config, pool, Arc::clone(&scan));
        Server {
            router: common::local(web::router(state)),
            scan,
        }
    }
}

struct Server {
    router: Router,
    scan: Arc<BackgroundScan>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.scan.shutdown();
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
    bytes: Vec<u8>,
}

impl Reply {
    fn header(&self, name: header::HeaderName) -> &str {
        self.headers
            .get(&name)
            .unwrap_or_else(|| panic!("no {name} header"))
            .to_str()
            .unwrap()
    }

    /// The rendered text of the part.
    fn text(&self) -> &str {
        let start = self
            .body
            .find("<div class=\"text\">")
            .expect("a reading page");
        let end = self.body[start..].find("</article>").unwrap() + start;
        &self.body[start..end]
    }

    /// The block ordinals rendered in the part.
    fn block_ids(&self) -> Vec<u32> {
        self.text()
            .split(" id=\"b")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap().parse().unwrap())
            .collect()
    }
}

impl Server {
    async fn get(&self, uri: &str) -> Reply {
        let request = Request::get(uri)
            .header(header::HOST, "127.0.0.1:8742")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            bytes,
        }
    }

    async fn get_owned(&self, uri: String) -> Reply {
        self.get(&uri).await
    }

    async fn ok(&self, uri: &str) -> Reply {
        let reply = self.get(uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.body);
        reply
    }

    /// Every part of a book, following the "next" links from part 1.
    async fn parts(&self, read_url: &str) -> Vec<Reply> {
        let mut parts = vec![self.ok(read_url).await];
        while let Some(next) = next_href(&parts.last().unwrap().body) {
            assert!(parts.len() < 100, "runaway next links");
            parts.push(self.ok(&next).await);
        }
        parts
    }
}

fn next_href(body: &str) -> Option<String> {
    let at = body.find("rel=\"next\"")?;
    let start = body[..at].rfind("href=\"")? + 6;
    Some(body[start..].split('"').next()?.replace("&amp;", "&"))
}

/// The whole book (main body) on one page.
fn whole() -> ReaderConfig {
    ReaderConfig {
        split: SplitMode::None,
        ..ReaderConfig::default()
    }
}

fn modes() -> Vec<ReaderConfig> {
    vec![
        ReaderConfig {
            split: SplitMode::None,
            ..ReaderConfig::default()
        },
        ReaderConfig {
            split: SplitMode::Section,
            section_depth: 1,
            ..ReaderConfig::default()
        },
        ReaderConfig {
            split: SplitMode::Section,
            section_depth: 3,
            ..ReaderConfig::default()
        },
        ReaderConfig {
            split: SplitMode::Size,
            part_size: 60,
            ..ReaderConfig::default()
        },
    ]
}

fn full_block_count() -> u32 {
    run_with_parser_stack(|| Fb2Parser.parse_content(FULL).unwrap().block_count() as u32)
}

#[tokio::test]
async fn every_block_is_rendered_once_in_every_mode() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let all: Vec<u32> = (1..=full_block_count()).collect();
    for mode in modes() {
        let server = lib.server("/", mode.clone());
        let parts = server.parts(&format!("/book/{id}/read")).await;
        let rendered: Vec<u32> = parts.iter().flat_map(Reply::block_ids).collect();
        assert_eq!(rendered, all, "{mode:?}");
        if mode.split == SplitMode::None {
            assert_eq!(parts.len(), 2, "main body and notes");
        }
    }
}

#[tokio::test]
async fn deep_links_resolve_to_the_right_part_in_every_mode() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    for mode in modes() {
        let server = lib.server("/", mode.clone());
        for n in 1..=full_block_count() {
            let reply = server.get(&format!("/book/{id}/read?at=b{n}")).await;
            assert_eq!(reply.status, StatusCode::SEE_OTHER, "{mode:?} b{n}");
            let location = reply.header(header::LOCATION).to_owned();
            let (url, fragment) = location.split_once('#').unwrap();
            assert_eq!(fragment, format!("b{n}"));
            assert!(url.starts_with(&format!("/book/{id}/read")), "{location}");
            let part = server.ok(url).await;
            assert!(part.block_ids().contains(&n), "{mode:?}: b{n} not in {url}");
        }
    }
}

#[tokio::test]
async fn part_numbers_and_block_ids_are_checked() {
    let lib = TestLibrary::new();
    let id = lib.id_of("chapters.fb2");
    let server = lib.server(
        "/",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let first = server.ok(&format!("/book/{id}/read")).await;
    assert!(first.body.contains("Part 1 of 3"));
    assert!(first.text().contains("Chapter 1, paragraph 1"));
    assert!(!first.body.contains("rel=\"prev\""));
    assert!(
        first
            .body
            .contains(&format!("href=\"/book/{id}/read?part=2\" rel=\"next\""))
    );
    let last = server.ok(&format!("/book/{id}/read?part=3")).await;
    assert!(last.text().contains("Chapter 3"));
    assert!(!last.body.contains("rel=\"next\""));
    for (part, expected) in [
        ("0", "Part 1 of 3"),
        ("x", "Part 1 of 3"),
        ("99", "Part 3 of 3"),
        ("18446744073709551615", "Part 3 of 3"),
        ("99999999999999999999999", "Part 1 of 3"),
    ] {
        let reply = server.ok(&format!("/book/{id}/read?part={part}")).await;
        assert!(reply.body.contains(expected), "{part}");
    }
    // `at` wins over `part`.
    let reply = server.get(&format!("/book/{id}/read?part=1&at=b11")).await;
    assert_eq!(
        reply.header(header::LOCATION),
        format!("/book/{id}/read?part=3#b11")
    );
    for at in ["b0", "b999", "x", "B1", "b01", ""] {
        let reply = server.get(&format!("/book/{id}/read?at={at}")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{at:?}");
    }
    for uri in ["/book/999/read", "/book/x/read", "/book/0/read"] {
        assert_eq!(server.get(uri).await.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn reading_page_has_toc_navigation_and_semantic_html() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server(
        "/",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let parts = server.parts(&format!("/book/{id}/read")).await;
    let html: String = parts.iter().map(|p| p.text()).collect();
    for part in [
        "<blockquote id=\"b2\" class=\"epigraph\">",
        "class=\"poem\">",
        "class=\"verse\"",
        "<table id=",
        "<th class=\"align-right\">Ships</th>",
        "<strong>винтовой</strong>",
        "H<sub>2</sub>O",
        "rel=\"noopener noreferrer nofollow\"",
        "class=\"note-ref\"",
        "<div class=\"body notes\">",
    ] {
        assert!(html.contains(part), "{part} missing in {html}");
    }
    // The note link leads to the notes part.
    let note_href = html
        .split("class=\"note-ref\"")
        .next()
        .and_then(|before| before.rsplit("href=\"").next())
        .and_then(|s| s.split('"').next())
        .unwrap();
    assert!(
        note_href.starts_with(&format!("/book/{id}/read?part=")),
        "{note_href}"
    );
    // Source anchors never become HTML ids.
    for anchor in ["ch1", "n1", "quote1"] {
        assert!(!html.contains(&format!("id=\"{anchor}\"")), "{anchor}");
    }

    let first = &parts[0];
    assert!(
        first.body.contains("<nav class=\"toc\""),
        "TOC in the sidebar"
    );
    assert!(first.body.contains("Глава 1 Смотритель"));
    assert!(first.body.contains("Примечания"));
    assert!(
        !first.body.contains("class=\"modes\""),
        "no library sidebar"
    );
    assert!(
        first.body.contains(&format!("href=\"/book/{id}\"")),
        "link to the card"
    );
}

#[tokio::test]
async fn books_without_contents_have_no_contents_tab() {
    let lib = TestLibrary::new();
    let server = lib.server("/", ReaderConfig::default());
    // One untitled section and no notes.
    let page = server
        .ok(&format!("/book/{}/read", lib.id_of("images.fb2")))
        .await
        .body;
    assert!(!page.contains("data-tab=\"toc\""), "{page}");
    assert!(!page.contains("<nav class=\"toc\""));
    assert!(page.contains("data-tab=\"bookmarks\""));
    assert!(page.contains("data-tab=\"marks\""));

    let page = server
        .ok(&format!("/book/{}/read", lib.id_of("chapters.fb2")))
        .await
        .body;
    assert!(page.contains("<a href=\"#tab-toc\" data-tab=\"toc\">Contents</a>"));
    assert!(page.contains("<nav class=\"toc\""));
}

#[tokio::test]
async fn images_are_served_from_the_content() {
    let lib = TestLibrary::new();
    let id = lib.id_of("images.fb2");
    let server = lib.server("/", ReaderConfig::default());
    let page = server.ok(&format!("/book/{id}/read")).await;
    let src = page
        .text()
        .split("<img src=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap()
        .replace("&amp;", "&")
        .to_owned();
    assert!(
        src.starts_with(&format!("/book/{id}/image/a%2Fb%20%231%3F.png?v=")),
        "{src}"
    );
    let image = server.ok(&src).await;
    assert_eq!(image.header(header::CONTENT_TYPE), "image/png");
    assert_eq!(
        image.header(header::CACHE_CONTROL),
        "public, max-age=31536000, immutable"
    );
    assert!(image.bytes.starts_with(b"\x89PNG"));

    for uri in [
        format!("/book/{id}/image/evil.svg"),
        format!("/book/{id}/image/missing.png"),
        "/book/999/image/x.png".to_owned(),
    ] {
        let reply = server.get(&uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }

    let text = page.text();
    assert!(!text.contains("javascript:"), "{text}");
    assert!(!text.contains("<script>"), "{text}");
    assert!(text.contains("&lt;script&gt;alert(2)&lt;/script&gt;"));
    assert!(
        text.contains("bad link"),
        "the text of a dropped link stays"
    );
}

#[tokio::test]
async fn books_in_archives_and_deep_books_are_read() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let zipped = lib.id_of("archive.zip");
    let reply = server.ok(&format!("/book/{zipped}/read")).await;
    assert!(reply.text().contains("Каждый вечер смотритель"));
    let deep = lib.id_of("deep.fb2");
    let reply = server.ok(&format!("/book/{deep}/read")).await;
    assert!(reply.text().contains("Deep text"));
}

#[tokio::test]
async fn content_is_cached_and_the_cache_survives_a_missing_file() {
    let lib = TestLibrary::new();
    let id = lib.id_of("chapters.fb2");
    let cache = lib.library.content_dir().join(format!("{id}.bin"));
    assert!(!cache.exists());
    lib.server("/", whole())
        .ok(&format!("/book/{id}/read"))
        .await;
    assert!(cache.is_file(), "the parsed content is cached");

    // A new server (no in-memory copy) reads the cache even though the file is gone.
    std::fs::remove_file(lib.dir.path().join("chapters.fb2")).unwrap();
    let reply = lib
        .server("/", whole())
        .ok(&format!("/book/{id}/read"))
        .await;
    assert!(reply.text().contains("Chapter 2, paragraph 3"));
}

#[tokio::test]
async fn changed_or_missing_files_ask_for_a_rescan() {
    let lib = TestLibrary::new();
    let server = lib.server("/", ReaderConfig::default());

    let changed = lib.id_of("chapters.fb2");
    lib.write(
        "chapters.fb2",
        &fb2("Other", "<section><p>New text</p></section>", ""),
    );
    let reply = server.get(&format!("/book/{changed}/read")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.body.contains("File not found"), "{}", reply.body);
    assert!(reply.body.contains("Rescan the library</button>"));
    assert!(
        !lib.library
            .content_dir()
            .join(format!("{changed}.bin"))
            .exists(),
        "nothing is cached for a changed file"
    );

    let missing = lib.id_of("full.fb2");
    std::fs::remove_file(lib.dir.path().join("full.fb2")).unwrap();
    let reply = server.get(&format!("/book/{missing}/read")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.body.contains("File not found"));

    let gone = lib.id_of("gone.fb2");
    let reply = server.get(&format!("/book/{gone}/read")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(reply.body.contains("File not found"));
}

#[tokio::test]
async fn broken_books_show_why_they_cannot_be_read() {
    let lib = TestLibrary::new();
    let server = lib.server("/", ReaderConfig::default());
    let id = lib.id_of("broken.fb2");
    let card = server.ok(&format!("/book/{id}")).await;
    assert!(
        !card.body.contains(">Read</a>"),
        "no Read button for an error book"
    );
    let reply = server.get(&format!("/book/{id}/read")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply.body.contains("Cannot read the book"),
        "{}",
        reply.body
    );
    assert!(reply.body.contains("invalid XML"), "the reason is shown");
}

#[tokio::test]
async fn base_path_applies_to_reader_links() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server(
        "/books",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let reply = server.ok(&format!("/books/book/{id}/read")).await;
    // The book title and epigraph are merged into chapter 1, which has the map.
    assert!(
        reply
            .text()
            .contains(&format!("src=\"/books/book/{id}/image/map.png?v="))
    );
    assert!(reply.body.contains(&format!(
        "href=\"/books/book/{id}/read?part=2\" rel=\"next\""
    )));
    let redirect = server.get(&format!("/books/book/{id}/read?at=b3")).await;
    assert!(
        redirect
            .header(header::LOCATION)
            .starts_with(&format!("/books/book/{id}/read"))
    );
    let card = server.ok(&format!("/books/book/{id}")).await;
    assert!(
        card.body
            .contains(&format!("href=\"/books/book/{id}/read\">Read</a>"))
    );
}

/// A book without chapters is cut by `reader.max_part_size` instead of becoming one huge
/// page; deep links still find every block.
#[tokio::test]
async fn long_parts_are_limited() {
    let lib = TestLibrary::new();
    let paragraphs: String = (1..=30)
        .map(|i| format!("<p>Paragraph {i}: {}</p>", "слово ".repeat(330)))
        .collect();
    lib.write("flat.fb2", &fb2("Flat", &paragraphs, ""));
    lib.scan();
    let id = lib.id_of("flat.fb2");
    let server = lib.server(
        "/",
        ReaderConfig {
            max_part_size: 20_000,
            ..ReaderConfig::default()
        },
    );
    let parts = server.parts(&format!("/book/{id}/read")).await;
    assert_eq!(
        parts.len(),
        3,
        "about 59 900 characters, at most 20 000 per part: three pieces, no short fourth"
    );
    assert!(parts[0].body.contains("Part 1 of 3"));
    assert!(
        parts[1].body.contains("Part 1 (2/3)"),
        "pieces are numbered"
    );
    let rendered: Vec<u32> = parts.iter().flat_map(Reply::block_ids).collect();
    assert_eq!(rendered, (1..=rendered.len() as u32).collect::<Vec<_>>());
    let last = *rendered.last().unwrap();
    let reply = server.get(&format!("/book/{id}/read?at=b{last}")).await;
    assert_eq!(
        reply.header(header::LOCATION),
        format!("/book/{id}/read?part=3#b{last}")
    );

    let unlimited = lib.server(
        "/",
        ReaderConfig {
            max_part_size: 0,
            ..ReaderConfig::default()
        },
    );
    assert_eq!(unlimited.parts(&format!("/book/{id}/read")).await.len(), 1);
}

/// The reader settings: name, allowed values (default first) and the `data-` attribute
/// that theme.js sets on `<html>`.
const READER_SETTINGS: [(&str, &[&str], &str); 4] = [
    (
        "font",
        &[
            "sans",
            "serif",
            "literata",
            "pt-serif",
            "merriweather",
            "lora",
            "inter",
            "jetbrains-mono",
        ],
        "rfont",
    ),
    (
        "leading",
        &["4", "0", "1", "2", "3", "5", "6", "7"],
        "rleading",
    ),
    ("width", &["3", "0", "1", "2", "4", "5", "6", "7"], "rwidth"),
    ("align", &["left", "justify"], "ralign"),
];

/// The reader settings set with − and + in the panel (besides the size).
const STEPPED: [&str; 2] = ["leading", "width"];

const THEMES: [&str; 10] = [
    "", "light", "sepia", "mist", "sage", "dark", "navy", "forest", "wine", "custom",
];

#[tokio::test]
async fn reader_settings_panel_is_on_read_pages_only() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server("/", whole());
    let read = server.ok(&format!("/book/{id}/read")).await;
    for part in [
        "class=\"icon-button focus-button\"",
        "aria-pressed=\"false\" hidden>",
        "popovertarget=\"reader-settings\"",
        "<div id=\"reader-settings\" class=\"reader-settings\" popover",
        "name=\"focus\"",
        "data-step=\"-1\"",
        "data-step=\"1\"",
        "class=\"settings-reset\"",
    ] {
        assert!(read.body.contains(part), "{part} missing");
    }
    for (name, values, _) in READER_SETTINGS {
        if STEPPED.contains(&name) {
            continue;
        }
        for value in values {
            // The font from a menu, the others from radios.
            let choice = if name == "font" {
                format!("<option value=\"{value}\"")
            } else {
                format!("name=\"{name}\" value=\"{value}\"")
            };
            assert!(read.body.contains(&choice), "{choice} missing");
        }
    }
    // Size, line spacing and width: − and + around the value, no radios.
    for name in ["size", "leading", "width"] {
        let fieldset = format!(
            "class=\"setting stepper{}\" data-name=\"{name}\">",
            if name == "size" { " size" } else { "" }
        );
        assert!(read.body.contains(&fieldset), "{fieldset} missing");
        assert!(
            !read
                .body
                .contains(&format!("type=\"radio\" name=\"{name}\"")),
            "{name} radios"
        );
    }
    assert_eq!(read.body.matches("<output class=\"step-value").count(), 3);
    assert!(read.body.contains("name=\"status\" value=\"on\""));
    // Keep screen on, with the note shown where the browser cannot.
    for value in ["off", "5", "10", "30"] {
        let radio = format!("name=\"awake\" value=\"{value}\"");
        assert!(read.body.contains(&radio), "{radio} missing");
    }
    assert!(read.body.contains("<fieldset class=\"setting awake\">"));
    // Line highlight, offered everywhere (not hidden as Page turn is).
    for value in ["off", "1", "2", "4"] {
        let radio = format!("name=\"highlight\" value=\"{value}\"");
        assert!(read.body.contains(&radio), "{radio} missing");
    }
    assert!(read.body.contains("<fieldset class=\"setting highlight\">"));
    assert!(read.body.contains("<p class=\"setting-note\" hidden>"));
    for theme in THEMES {
        let radio = format!("name=\"theme\" value=\"{theme}\"");
        assert!(read.body.contains(&radio), "{radio} missing");
        // Each circle has its theme's class (reader.css colors it, reader.js reads it).
        let class = if theme.is_empty() { "auto" } else { theme };
        let label = format!(
            "<label class=\"swatch swatch-{class}\" title=\"{}\"><input type=\"radio\" name=\"theme\" value=\"{theme}\">",
            class[..1].to_uppercase() + &class[1..]
        );
        assert!(read.body.contains(&label), "{label} missing");
    }
    // Two rows of circles: Auto and the light themes, then Custom (under Auto) and the
    // dark ones.
    let rows: Vec<&str> = read
        .body
        .split("<div class=\"swatch-row\">")
        .skip(1)
        .map(|r| r.split("</div>").next().unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    for (row, themes) in rows.iter().zip([
        &["", "light", "sepia", "mist", "sage"][..],
        &["custom", "dark", "navy", "forest", "wine"][..],
    ]) {
        let values: Vec<&str> = row
            .split("name=\"theme\" value=\"")
            .skip(1)
            .map(|v| v.split('"').next().unwrap())
            .collect();
        assert_eq!(&values[..], themes, "{row}");
    }
    // A second tap on Auto shows the other side's theme for now, in this browser only,
    // until the system scheme changes (at most 12 hours); choosing a theme ends it.
    let theme_js = server
        .ok("/assets/theme.js")
        .await
        .body
        .replace("\r\n", "\n");
    for part in [
        "const FLIP_KEY = \"shelfgauge-auto-flip\";",
        "const FLIP_MS = 12 * 60 * 60 * 1000;",
        "const side = night.matches !== autoFlipped() ? \"tdark\" : \"tlight\";",
        "// A theme chosen, or Auto chosen anew: Auto follows the system again.\n    putFlip(false);",
        "flipAuto,",
    ] {
        assert!(theme_js.contains(part), "{part} missing in theme.js");
    }
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_js.contains("settings.flipAuto();\n          syncTheme();"));
    // Auto's day and night menus and Custom's colors, hidden until their theme.
    for (name, values) in [
        ("tlight", &["light", "sepia", "mist", "sage", "custom"][..]),
        ("tdark", &["dark", "navy", "forest", "wine", "custom"][..]),
    ] {
        let select = read
            .body
            .split(&format!("<select id=\"theme-{name}\" name=\"{name}\">"))
            .nth(1)
            .and_then(|rest| rest.split("</select>").next())
            .unwrap_or_else(|| panic!("the {name} menu"));
        let options: Vec<&str> = select
            .split("<option value=\"")
            .skip(1)
            .map(|o| o.split('"').next().unwrap())
            .collect();
        assert_eq!(options, values, "{name}");
    }
    assert!(
        !read.body.contains("name=\"tlight\" value="),
        "no circles for Day"
    );
    for part in [
        "<fieldset class=\"setting theme-pair\" hidden>",
        "<fieldset class=\"setting theme-colors\" hidden>",
        "<input type=\"color\" name=\"cbg\">",
        "<input type=\"color\" name=\"caccent\">",
    ] {
        assert!(read.body.contains(part), "{part} missing");
    }
    // Neither the panel nor the reader assets on library pages.
    for uri in ["/bookshelf".to_owned(), format!("/book/{id}")] {
        let page = server.ok(&uri).await;
        for part in ["reader-settings", "focus-button", "reader.css", "reader.js"] {
            assert!(!page.body.contains(part), "{part} on {uri}");
        }
        // The CSP stays the same: no inline styles or scripts.
        assert_eq!(
            page.header(header::CONTENT_SECURITY_POLICY),
            read.header(header::CONTENT_SECURITY_POLICY)
        );
    }
    let csp = read.header(header::CONTENT_SECURITY_POLICY);
    assert!(csp.starts_with("default-src 'self';"), "{csp}");
    assert!(!csp.contains("unsafe-inline"), "{csp}");
}

/// My account in the hub reader folds its sections (V3 Phase 56.5): a notice that sends the
/// person there names the section, which is then opened.
#[test]
fn notices_lead_to_a_section_of_my_account() {
    let hub = include_str!("../assets/hub/hub.js");
    for section in ["keys", "devices"] {
        let link = format!("/device#{section}-${{p.account}}`");
        let id = format!("foldSection(`{section}-${{p.account}}`");
        assert!(hub.contains(&link) && hub.contains(&id), "{section}");
    }
    assert!(hub.contains("openNamedSection();"));
    let plain = "action: el(\"a\", { href: `${base}/device` }";
    assert!(!hub.contains(plain), "a notice without its section");
    let mail = include_str!("../assets/hub/mail.js");
    assert!(mail.contains("/device#mail`") && hub.contains("foldSection(`mail-${p.account}`"));
}

/// The program and the hub reader keep the folded lists of the Bookshelf under one key:
/// app.js writes it on both, hub.js reads it when it draws the shelf.
#[test]
fn the_bookshelf_remembers_its_folded_lists() {
    let app = include_str!("../assets/app.js");
    let hub = include_str!("../assets/hub/hub.js");
    assert!(app.contains(r#"const FOLDED_KEY = "shelfgauge-folded";"#));
    assert!(hub.contains(r#"localValue("shelfgauge-folded")"#));
    let home = include_str!("../templates/home.html");
    for name in ["reading", "shelf"] {
        assert!(
            home.contains(&format!(r#"data-fold="{name}" open"#)),
            "{name}"
        );
        assert!(hub.contains(&format!(r#"shelfList("{name}", "#)), "{name}");
    }
}

#[tokio::test]
async fn reader_settings_assets_agree_on_the_values() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let theme_js = server
        .ok("/assets/theme.js")
        .await
        .body
        .replace("\r\n", "\n");
    // Windows checkouts may embed CRLF line endings.
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    let style_css = server
        .ok("/assets/style.css")
        .await
        .body
        .replace("\r\n", "\n");

    // theme.js whitelists exactly the panel's values, the default first; reader.css has
    // a preset for every value but the default (which is the stylesheet's own value).
    for (name, values, attr) in READER_SETTINGS {
        let list = values
            .iter()
            .map(|v| format!("\"{v}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let whitelist = format!("{name}: [{list}],");
        assert!(theme_js.contains(&whitelist), "{whitelist} missing");
        assert!(theme_js.contains(&format!("{name}: \"{attr}\",")), "{attr}");
        assert!(
            !reader_css.contains(&format!("[data-{attr}=\"{}\"]", values[0])),
            "no preset for the default {name}"
        );
        for value in &values[1..] {
            let preset = format!(":root[data-{attr}=\"{value}\"] {{");
            assert!(reader_css.contains(&preset), "{preset} missing");
        }
    }
    // The running head and status line: on by default.
    assert!(theme_js.contains("status: [\"on\", \"off\"],"));
    assert!(theme_js.contains("status: \"rstatus\","));
    assert!(reader_css.contains(":root[data-rstatus=\"off\"] {"));
    // Keep screen on: 10 minutes by default, read by reader.js (no CSS preset).
    assert!(theme_js.contains("awake: [\"10\", \"off\", \"5\", \"30\"],"));
    assert!(theme_js.contains("awake: \"rawake\","));
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    for part in [
        "navigator.wakeLock.request(\"screen\")",
        "root.dataset.rawake || \"10\"",
        "attributeFilter: [\"data-rawake\"]",
        "document.addEventListener(\"visibilitychange\"",
        "setupWakeLock();",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
    // Page turn: the shutter by default, Fade slides and fades, Off turns at once (read
    // by reader.js, no CSS preset); the setting is offered on touch screens only.
    assert!(theme_js.contains("turn: [\"shutter\", \"fade\", \"off\"],"));
    assert!(theme_js.contains("turn: \"rturn\","));
    // Line highlight: 1 s by default, Off lights no line but the last page's kept one.
    assert!(theme_js.contains("highlight: [\"1\", \"off\", \"2\", \"4\"],"));
    assert!(theme_js.contains("highlight: \"rhighlight\","));
    for part in [
        "const value = document.documentElement.dataset.rhighlight;",
        "return seconds > 1 ? seconds * 1000 : TURN_LINE_MS;",
        "const duration = lineLitMs();\n    if (!stay && duration === 0) {\n      return;",
        "const hold = 1 - TURN_LINE_FADE_MS / duration;",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
    for part in [
        "document.documentElement.dataset.rturn !== \"off\"",
        "if (!animatedTurns()) {\n      scroll();",
        "document.documentElement.dataset.rturn !== \"fade\"",
        "if (shutterTurns()) {\n      shutter(forward, scroll);",
        "const canDrag = shutterTurns;",
        "turnField.hidden = !coarse.matches;",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
    // Sizes: 15 steps, 14 to 28px a pixel apart; 4 (18px, the old size) is the default.
    assert!(theme_js.contains(
        "size: [\"4\", \"0\", \"1\", \"2\", \"3\", \"5\", \"6\", \"7\", \"8\", \"9\", \"10\", \"11\", \"12\", \"13\", \"14\"],"
    ));
    for step in (0..15).filter(|s| *s != 4) {
        let rule = format!(":root[data-rsize=\"{step}\"] {{\n  --reader-size: ");
        let rem = f64::from(14 + step) / 16.0;
        assert!(
            reader_css.contains(&format!("{rule}{rem}rem;")),
            "size step {step}"
        );
    }
    // The base rules consume the properties, with the old values as defaults.
    for rule in [
        "max-width: var(--reader-width, 40rem);",
        "font-family: var(--reader-font, inherit);",
        "font-size: var(--reader-size, 1.125rem);",
        "line-height: var(--reader-leading, 1.65);",
        "text-align: var(--reader-align, start);",
    ] {
        assert!(style_css.contains(rule), "{rule} missing");
    }
    // Every theme of the panel exists (light is the plain `:root` palette); the
    // list of themes `t` cycles through is theme.js's.
    for theme in &THEMES[1..] {
        assert!(
            theme_js.contains(&format!("\"{theme}\"")),
            "{theme} in THEMES"
        );
        if *theme == "custom" {
            // theme.js sets its palette; without JavaScript it shares Dark's block
            // (a dark background) or the plain `:root` one.
            assert!(style_css.contains(
                ":root[data-theme=\"custom\"][data-cscheme=\"dark\"],\n:root[data-theme=\"dark\"] {"
            ));
        } else if *theme != "light" {
            assert!(style_css.contains(&format!(":root[data-theme=\"{theme}\"] {{")));
        }
    }
    // With Auto, `data-theme` is the theme shown (the day's or the night's): the
    // choice is read through `choice()` only.
    let app_js = server.ok("/assets/app.js").await.body.replace("\r\n", "\n");
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    for (name, js) in [("app.js", &app_js), ("reader.js", &reader_js)] {
        assert!(!js.contains("dataset.theme"), "{name} reads dataset.theme");
        assert!(js.contains(".choice()"), "{name} without choice()");
    }
    assert!(theme_js.contains("tlight: [\"light\", \"sepia\", \"mist\", \"sage\", \"custom\"],"));
    // Buttons that need JavaScript stay hidden without it.
    assert!(style_css.contains(".icon-button[hidden] {\n  display: none;"));
    // Focus mode is styled in reader.css only, so it never touches library pages.
    assert!(reader_css.contains(":root.reading-focus .sidebar"));
    assert!(!style_css.contains("reading-focus"));
}

/// A phone-sized screen is always in focus mode: theme.js ignores leaving it there and
/// follows the media query after the load, and the sidebar opens over the text in
/// focus mode (a jump within the part once left focus mode for good).
#[tokio::test]
async fn a_phone_is_always_in_focus_mode() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let theme_js = server
        .ok("/assets/theme.js")
        .await
        .body
        .replace("\r\n", "\n");
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(theme_js.contains("function setFocus(on) {\n    if (phone.matches) {\n      return;"));
    assert!(theme_js.contains("phone.addEventListener(\"change\", applyFocus);"));
    assert!(reader_css.contains(
        ":root.reading-focus body.sidebar-shown .sidebar {\n    z-index: 17;\n    display: block;"
    ));
    assert!(
        reader_css
            .contains(":root.reading-focus body.sidebar-shown .topbar {\n    transform: none;")
    );
    assert!(reader_css.contains(".focus-toggle:has(input[name=\"focus\"])"));
    assert!(
        reader_js
            .contains("if (!focused() || phone() || !event.target.closest(\".sidebar-toggle\"))")
    );
}

/// The line cut by the bottom edge is found from the boxes of the text across the whole
/// column, not from one caret probe in the middle (which missed short lines, spaces at
/// a line break and whitespace between inline elements); the cover and the page turn
/// use the same search,
/// and the cover is placed again at rest after any scroll (also
/// without `scrollend`), after a finger lifts and when the text or status line resizes.
#[tokio::test]
async fn the_cut_line_is_found_across_the_column() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    let line_at = reader_js
        .split("function lineAt(y) {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("lineAt in reader.js");
    for part in [
        "const all = leaves();",
        "document.createTreeWalker(leaf, NodeFilter.SHOW_TEXT)",
        "range.selectNodeContents(node);",
        "r.width > 0 && r.height > 0",
        "leaf.closest(\"table\")",
        "return caretLineAt(y);",
    ] {
        assert!(line_at.contains(part), "{part} missing in lineAt");
    }
    assert!(
        !line_at.contains("caretPositionFromPoint"),
        "lineAt probes the caret"
    );
    // The cover and a forward turn take the same line: cut by the edge. A turn within the part
    // is measured by turnScroll (for a tap and for a swipe leading the shutter).
    let turn_page = reader_js
        .split("function turnScroll(forward) {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("turnScroll in reader.js");
    assert!(turn_page.contains("let line = cutLine();"));
    // A line found within LINE_SLOP of the bottom edge but whole on the page is not
    // repeated: the next page starts after it.
    assert!(turn_page.contains("const at = lineAt(bottom - 1);"));
    assert!(turn_page.contains("at.bottom <= bottom + 1"));
    // The edge in the space between paragraphs: the first line past it, else right
    // after the last whole line before it, not a page less one line (that repeated the
    // last line of the page at the top of the next one).
    assert!(turn_page.contains("line = lineBeyond(edge, dir, 2 * lineHeight);"));
    assert!(turn_page.contains("lineBeyond(edge, -dir, lineHeight)"));
    let line_beyond = reader_js
        .split("function lineBeyond(y, dir, reach) {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("lineBeyond in reader.js");
    // It never skips an image or a table.
    assert!(line_beyond.contains("text.querySelectorAll(OBJECTS)"));
    assert!(
        reader_js.contains("const OBJECTS = \"img, svg, video, picture, object, iframe, table\";")
    );
    let cut_line = reader_js
        .split("function cutLine() {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("cutLine in reader.js");
    for part in [
        "const line = lineAt(bottom - 1);",
        "line.bottom <= bottom + 1",
    ] {
        assert!(cut_line.contains(part), "{part} missing in cutLine");
    }
    // The fades of the running head and the status line take no room of a page: they show
    // only while the covers are off (scrolling), the head's also over a line it cuts.
    assert!(!reader_js.contains("FADE_SLACK"));
    assert!(!reader_js.contains("getComputedStyle(head, \"::after\")"));
    assert!(reader_js.contains("showFades(true, false);"));
    assert!(reader_js.contains("showFades(false, cutTop());"));
    // With tight spacing the cover starts at the cut line's letters: the line before
    // reaches into its box.
    assert!(reader_js.contains("const start = line.top + lettersBelow(line);"));
    let cover_cut = reader_js
        .split("function coverCut() {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("coverCut in reader.js");
    assert!(cover_cut.contains("const line = cutLine();"));
    // What is left of the line before the page (its descenders) is covered too, whether or not a line is cut at the bottom; a line reaching
    // into the page is not.
    assert!(
        cover_cut.find("coverTop();").expect("coverTop in coverCut")
            < cover_cut.find("cutLine()").unwrap()
    );
    assert!(reader_js.contains("line.bottom <= top + LINE_SLOP && line.top < head"));
    // With tight spacing the boxes of the two lines overlap: the line before is told by
    // the line that starts the page, and the cover ends above that line's letters.
    assert!(reader_js.contains("Math.min(line.bottom, first.top + lettersBelow(first))"));
    assert!(reader_js.contains("for (const cover of [cutCover, topCover]) {"));
    let setup_cut = reader_js
        .split("function setupCut() {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("setupCut in reader.js");
    assert!(
        !setup_cut.contains("onscrollend"),
        "the idle timer depends on scrollend"
    );
    for part in [
        "hideCut();\n      // Always armed",
        "window.addEventListener(\"scrollend\", atRest, { signal });",
        "\"touchend\", \"touchcancel\"",
        "if (!touching) {\n        coverCut();",
        "new ResizeObserver(later)",
        "observer.observe(text);",
    ] {
        assert!(setup_cut.contains(part), "{part} missing in setupCut");
    }
    // Less than a page before the end of a part the turn moves less than a page, and
    // the browser may settle the scroll later: the light sits in the document, on the
    // kept line, wherever the scroll ends.
    assert!(reader_js.contains("const at = window.scrollY + delta;\n"));
    assert!(reader_js.contains(
        "const light = () => {\n        if (band) {\n          lightLine(band[0] + at, band[1] + at, last);"
    ));
    // There, turning forward with less than the turn left to scroll, the line stays
    // lit until the reader's next action (keepLit), put out at once by another width;
    // a band still lit goes out.
    assert!(reader_js.contains("const last = room < delta - 1;"));
    assert!(reader_js.contains("if (stay) {\n      keepLit(mark);"));
    assert!(
        reader_js.contains(
            "for (const type of [\"touchstart\", \"wheel\", \"keydown\", \"mousedown\"]) {"
        )
    );
    assert!(reader_js.contains("if (window.innerWidth !== width) {"));
    assert!(reader_js.contains("turnLineStay?.abort();"));
    assert!(reader_js.contains(
        "for (const old of document.querySelectorAll(\".turn-line\")) {\n      old.remove();"
    ));
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_css.contains(".turn-line {\n  position: absolute;"));
    assert!(reader_css.contains(".page-cut,\n.page-cut-top {\n  position: absolute;"));
    assert!(reader_css.contains(":root.sg-uncovered .status-line::before {\n  opacity: 1;"));
    assert!(reader_css.contains(".page-cut-top[hidden] {\n  display: none;"));
    // A turn back covers the cut line as any turn does (no pause of the cover).
    assert!(!reader_js.contains("cutPaused"));
    assert!(reader_js.contains("if (selecting() || !document.documentElement.classList"));
    // A turn back goes to exactly the page a turn forward came from: the turns made
    // are kept with the layout and matched by where the page is now.
    assert!(
        turn_page.contains("if (!forward) {\n      return turnBack(top, bottom, lineHeight, key);")
    );
    let turn_back = reader_js
        .split("function turnBack(top, bottom, lineHeight, key) {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("turnBack in reader.js");
    for part in [
        "if (made.key === key && Math.abs(made.to - window.scrollY) <= TURN_SETTLE) {",
        "turnsMade.pop();",
        "delta = back.from - window.scrollY;",
        // Without one, the line at the top now is the line cut at the bottom of the
        // page before, as a turn forward from there takes it.
        "const first = lineAt(top + 2 * LINE_SLOP + 1) || lineBeyond(top, 1, 2 * lineHeight);",
        "const aligned = first.top - bottom;",
        "undoTurnMade = () => {\n          turnsMade.push(back);",
    ] {
        assert!(turn_back.contains(part), "{part} missing in turnBack");
    }
    // No line lit turning back.
    assert!(!turn_back.contains("lightLine"));
    assert!(
        reader_js.contains(
            "const made = { from, to: window.scrollY, key };\n      turnsMade.push(made);"
        )
    );
    // A swipe let go scrolls back and undoes what the turn did to the turns made.
    assert!(reader_js.contains(
        "window.scrollTo({ top: before, behavior: \"instant\" });\n      undoTurnMade?.();"
    ));
    for part in [
        "text.offsetWidth,",
        "style.fontSize,",
        "style.lineHeight,",
        "style.fontFamily,",
        "document.documentElement.scrollHeight,",
    ] {
        assert!(reader_js.contains(part), "{part} missing in turnLayout");
    }
    // A text replaced since (the hub's reader app) builds the leaf list again.
    assert!(reader_js.contains("!leafCache[0].isConnected"));
}

/// In focus mode only the reader's own scroll up shows the top bar, not a scroll the
/// browser makes itself (the window got taller at the end of a part, as when a phone's
/// browser takes away its bar about the network, or the text above got shorter).
#[tokio::test]
async fn only_the_readers_scroll_shows_the_top_bar() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    for part in [
        "for (const type of [\"touchmove\", \"wheel\", \"keydown\", \"mousedown\"]) {\n      window.addEventListener(type, () => {\n        handUntil = Date.now() + HAND_SCROLL_MS;",
        // A fling goes on without the finger.
        "if (byHand) {\n        handUntil = Date.now() + HAND_SCROLL_MS;",
        "if (byHand || !back) {\n        peek(back);",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
    assert!(!reader_js.contains("peek(delta < 0"));
}

/// A scroll down lights the reading place: the line reading goes on from, after the
/// last whole line at the bottom (that line itself when no whole text line follows it:
/// an image or a table, the end of the part, a short scroll). A scroll up, back to what
/// was read, lights no line (nor does a turn back). The lit line must be seen on the
/// page, counted from right below the running head or the top bar (a line
/// cut by up to a quarter of its box, is seen).
#[tokio::test]
async fn a_scroll_down_lights_the_reading_place() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    let setup = reader_js
        .split("function setupScrollLine() {")
        .nth(1)
        .and_then(|rest| rest.split("\n  }\n").next())
        .expect("setupScrollLine in reader.js");
    for part in [
        "const measure = () => ({ y: window.scrollY, down: bottomLine(readableEdges().bottom) });",
        "if (done.spoiled || selecting() || delta < SCROLL_LINE_MIN) {",
        "const seen = done.down;",
        "const found = lineBeyond(seen.bottom - window.scrollY + 1, 1, 3 * lineHeight);",
        "if (readable(next)) {\n        line = next;",
        "if (readable(line)) {\n        lightLine(line.top, line.bottom, false);",
        "line.top - window.scrollY >= edges.top - topCut(line) &&",
    ] {
        assert!(setup.contains(part), "{part} missing in setupScrollLine");
    }
    // Nothing is measured at the top for a scroll up.
    assert!(!setup.contains("done.up"));
    assert!(!reader_js.contains("function edgeLine("));
    assert!(
        reader_js
            .contains("function readableEdges() {\n    return { top: topLimit(false), bottom:")
    );
    assert!(reader_js.contains("+ (gap ? 4 : 0);"));
    assert!(reader_js.contains("return readingTop(gap);"));
    assert!(
        reader_js
            .contains("return Math.max(top.getBoundingClientRect().bottom, 0) + (gap ? 4 : 0);")
    );
    assert!(reader_js.contains("const TOP_SLACK = 0.25;"));
}

/// Firefox on Android reports a bottom safe-area inset while its toolbar is shown,
/// though the page never reaches under the navigation bar: the status line grew and
/// jumped up. Gecko gets no inset; the status line and the note panel use the variable.
/// Selecting text for a quote (Phase 31.9): the actions are made once per selection
/// and only updated, a phone gets a bar in place of the status line, the reader holds
/// still while a selection exists, and a tap on the text keeps it.
#[tokio::test]
async fn selecting_text_holds_the_reader_still() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    let section = |name: &str| {
        reader_js
            .split(&format!("function {name}("))
            .nth(1)
            .and_then(|rest| rest.split("\n  }\n").next())
            .unwrap_or_else(|| panic!("{name} in reader.js"))
            .to_owned()
    };
    // Made once, then updated: no removal on a change of the selection.
    let show = section("showActions");
    assert!(show.contains("if (!popup) {"), "{show}");
    assert!(!show.contains("hidePopup()"), "{show}");
    let on_selection = section("onSelection");
    assert!(!on_selection.contains("showMarkButton"));
    assert!(on_selection.contains("showActions();"));
    // Quote saves at once, Note opens the form; both from the cached range.
    let fill = section("fillActions");
    assert!(fill.contains("() => saveQuote(null)"), "{fill}");
    assert!(fill.contains("showNoteForm"), "{fill}");
    assert!(section("saveQuote").contains("const range = held && held.range;"));
    let setup = section("setupMarks");
    assert!(
        setup.contains("held = { range: range.cloneRange() };"),
        "{setup}"
    );
    // The bar: at the bottom by CSS (kept there while the toolbar slides), lifted above
    // the keyboard only while the note is typed; in place of the status line.
    let place_bar = section("placeBar");
    assert!(
        place_bar.contains("const lift = formOpen && view"),
        "{place_bar}"
    );
    assert!(
        place_bar.contains("view.offsetTop + view.height"),
        "{place_bar}"
    );
    assert!(!place_bar.contains("style.top"), "{place_bar}");
    assert!(setup.contains("visualViewport?.addEventListener(\"resize\", placeBar, { signal })"));
    // The reader holds still: the cut cover, the top bar on a scroll and at the top edge.
    assert!(section("coverCut").contains("selecting()"));
    assert!(reader_js.contains("if (Date.now() < pageTurnUntil || selecting()) {"));
    assert!(reader_js.contains("if (!focused() || panelOpen() || selecting()) {"));
    // On a touch screen the selection stays the browser's: the bar has Quote alone, which
    // starts the quote mode; there taps take whole words, turn no page, and a swipe does
    // not leave the part.
    assert!(!reader_js.contains("setupSelectingTaps"));
    assert!(
        fill.contains(r#"popupButton("Quote", "Make a quote of this text", startQuoting)"#),
        "{fill}"
    );
    let start = section("startQuoting");
    assert!(start.contains("clearSelection();"), "{start}");
    assert!(section("tapWord").contains("from - next.from < next.to - to"));
    assert!(section("setupPaging").contains("tapWord(touch.clientX, touch.clientY);"));
    assert!(section("turnPage").contains("if (quoting) {"));
    assert!(section("hidePopup").contains("quoting = null;"));
    assert!(setup.contains("if (quoting) {"), "{setup}");
    // A collapse right after Cancel in the note form is undone.
    assert!(setup.contains("Date.now() < keepSelectionUntil"), "{setup}");
    // Cancel in the note form: the form goes before the selection is put back (removing
    // the focused note collapsed it), and a collapse right after is undone.
    let cancel = section("cancelForm");
    let blur = cancel
        .find("document.activeElement.blur()")
        .expect("blur in cancelForm");
    let restore = cancel
        .find("restoreSelection();")
        .expect("restore in cancelForm");
    assert!(blur < restore, "{cancel}");
    assert!(
        cancel.contains("keepSelectionUntil = Date.now() + 400;"),
        "{cancel}"
    );
    // A selection after a quick tap is dropped only within the double tap's time.
    assert!(reader_js.contains("tapSelectionUntil = Date.now() + 350;"));
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_css.contains(":root.marking .status-line {\n  display: none !important;"));
    assert!(reader_css.contains(":root.marking body {\n  padding-bottom: var(--mark-bar-height"));
    assert!(reader_css.contains("::highlight(sg-pending)"));
    assert!(reader_css.contains(":root.quoting .text {\n  -webkit-touch-callout: none;"));
    // The toast of the last quote neither covers nor catches the bar's buttons.
    assert!(reader_css.contains(".reader-toast {\n  pointer-events: none;"));
    assert!(reader_css.contains(
        ":root.marking .reader-toast {\n  bottom: calc(var(--mark-bar-height, 0px) + 0.75rem);"
    ));
}

#[tokio::test]
async fn gecko_gets_no_bottom_inset() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_css.contains("--safe-bottom: env(safe-area-inset-bottom, 0px);"));
    assert!(
        reader_css
            .contains("@supports (-moz-appearance: none) {\n  :root {\n    --safe-bottom: 0px;")
    );
    assert!(reader_css.contains("padding-bottom: var(--safe-bottom);"));
    assert!(reader_css.contains("bottom: calc(1.75rem + 0.5rem + var(--safe-bottom));"));
    // Every other bottom inset of a fixed reader element goes through the variable.
    assert_eq!(reader_css.matches("env(safe-area-inset-bottom").count(), 1);
}

/// The value of attribute `name` in the first tag that has it.
fn attribute(body: &str, name: &str) -> Option<u16> {
    let start = body.find(&format!(" {name}=\""))? + name.len() + 3;
    body[start..].split('"').next()?.parse().ok()
}

#[tokio::test]
async fn read_pages_carry_the_running_head_and_progress() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server(
        "/",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let parts = server.parts(&format!("/book/{id}/read")).await;
    assert!(parts.len() > 2, "several parts");
    // The running head carries the chapter in effect at the part start (the status line
    // none, so its track keeps its length); before the first chapter the authors and the
    // title.
    let heads: Vec<String> = parts
        .iter()
        .map(|part| {
            assert!(
                part.body
                    .contains("<div class=\"running-head\" aria-hidden=\"true\">")
            );
            assert!(!part.body.contains("status-chapter"));
            let rest = part
                .body
                .split("<span class=\"running-title\"")
                .nth(1)
                .unwrap();
            let text = rest.split('>').nth(1).unwrap();
            text.split('<').next().unwrap().to_owned()
        })
        .collect();
    assert_eq!(
        heads,
        [
            "Сидоров Иван Петрович, The Lighthouse Keeper · Старый маяк",
            "Глава 2",
            "Примечания"
        ]
    );
    // Progress per part, in ten-thousandths: from 0 to 10 000 without gaps; the notes
    // part has none of its own.
    let (main, notes): (Vec<_>, Vec<_>) = parts
        .iter()
        .partition(|p| attribute(&p.body, "data-progress-start").is_some());
    assert_eq!(notes.len(), 1, "only the notes part has no progress");
    // It comes after the main text: 100 %, so the status line looks as elsewhere.
    assert!(
        notes[0]
            .body
            .contains("<span class=\"status-progress\">100 %</span>")
    );
    let ranges: Vec<(u16, u16)> = main
        .iter()
        .map(|p| {
            (
                attribute(&p.body, "data-progress-start").unwrap(),
                attribute(&p.body, "data-progress-end").unwrap(),
            )
        })
        .collect();
    assert_eq!(ranges.first().unwrap().0, 0, "{ranges:?}");
    assert_eq!(ranges.last().unwrap().1, 10_000, "{ranges:?}");
    for pair in ranges.windows(2) {
        assert!(pair[0].0 <= pair[0].1, "{ranges:?}");
        assert_eq!(pair[0].1, pair[1].0, "contiguous: {ranges:?}");
    }
    // The server-rendered label is the progress at the start of the part.
    let second = main[1];
    let start = attribute(&second.body, "data-progress-start").unwrap();
    assert!(second.body.contains(&format!(
        "<span class=\"status-progress\">{} %</span>",
        start / 100
    )));
}

/// The way back from a link in the book comes with an x that stays here, above the
/// text and in the status line; there the pair takes the place of the track and the
/// figure, and the page numbers keep away while it is shown.
#[tokio::test]
async fn the_way_back_has_an_x_and_replaces_the_track() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server("/", ReaderConfig::default());
    let page = server.ok(&format!("/book/{id}/read")).await.body;
    assert!(page.contains(
        "<a class=\"back-to-text\" lang=\"en\" hidden>&nbsp;Back to text</a><button type=\"button\" class=\"icon-button return-close\" lang=\"en\" title=\"Stay here\" aria-label=\"Stay here\" hidden>×</button>"
    ));
    assert!(page.contains(
        "<a class=\"back-to-text\" lang=\"en\" tabindex=\"-1\" hidden>&nbsp;Back to text</a>\n  <button type=\"button\" class=\"icon-button return-close\" lang=\"en\" tabindex=\"-1\" title=\"Stay here\" hidden>×</button>"
    ));
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_css.contains(
        ".status-line.returning :is(.track, .status-progress, .status-pages) {\n  display: none;"
    ));
    assert!(
        reader_css
            .contains(":root.topbar-peek .status-line.has-pages:not(.returning) .status-pages,")
    );
    // A hidden x stays hidden on touch screens, where a later rule gives it a display.
    assert!(
        reader_css
            .contains(".status-line .return-close[hidden],\n.reader-head .return-close[hidden] {")
    );
    // The figure sits close to the track's end: a narrow gap, room for "NN %" only.
    assert!(reader_css.contains(".status-line .bar {\n  gap: 0.5rem;"));
    assert!(reader_css.contains(".status-progress {\n  flex: none;\n  min-width: 4.2ch;"));
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_js.contains("line.classList.toggle(\"returning\", on);"));
    // The x forgets the way back, so the position is saved again.
    assert!(reader_js.contains(
        "close.addEventListener(\"click\", () => {\n        writeReturn(null);\n        hideReturn();"
    ));
}

/// All values of attribute `name`, in document order.
fn attributes(body: &str, name: &str) -> Vec<String> {
    body.split(&format!(" {name}=\""))
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn the_track_has_chapter_ticks_and_progress_links_open_the_place() {
    let lib = TestLibrary::new();
    let id = lib.id_of("chapters.fb2");
    let server = lib.server("/", whole());
    let read = server.ok(&format!("/book/{id}/read")).await;
    assert!(read.body.contains(&format!(
        "<div class=\"track\" data-href=\"/book/{id}/read\" hidden>"
    )));
    // Three chapters of equal length: ticks at their starts, in order.
    let titles = attributes(&read.body, "data-title");
    assert_eq!(titles, ["Chapter 1", "Chapter 2", "Chapter 3"]);
    let at: Vec<u64> = attributes(&read.body, "data-at")
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
    assert_eq!(at.len(), 3);
    assert_eq!(at[0], 0);
    assert!(
        at[1] > 3000 && at[1] < 3400 && at[2] > 6500 && at[2] < 6800,
        "{at:?}"
    );

    // `?progress=` opens the main-text block at that share: a chapter's start opens its
    // title, the end the last paragraph.
    let location = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        reply.header(header::LOCATION).to_owned()
    };
    let open = |share: u64| server.get_owned(format!("/book/{id}/read?progress={share}"));
    assert_eq!(location(open(0).await), format!("/book/{id}/read#b1"));
    let chapter_two = location(open(at[1]).await);
    let block = chapter_two.rsplit('#').next().unwrap().to_owned();
    assert!(
        read.body
            .contains(&format!("<p id=\"{block}\" class=\"title-line\">Chapter 2")),
        "{block}"
    );
    let last = *read.block_ids().last().unwrap();
    assert_eq!(
        location(open(10_000).await),
        format!("/book/{id}/read#b{last}")
    );
    // Split into parts: the redirect names the part.
    let parts = lib.server(
        "/",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let reply = parts
        .get(&format!("/book/{id}/read?progress={}", at[2]))
        .await;
    let target = location(reply);
    assert!(
        target.starts_with(&format!("/book/{id}/read?part=3#b")),
        "{target}"
    );
    for bad in ["10001", "-1", "abc", "", "1.5"] {
        let reply = server.get(&format!("/book/{id}/read?progress={bad}")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{bad}");
    }
}

#[tokio::test]
async fn progress_links_never_open_the_notes() {
    let lib = TestLibrary::new();
    let id = lib.id_of("full.fb2");
    let server = lib.server(
        "/",
        ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
    );
    let parts = server.parts(&format!("/book/{id}/read")).await;
    let notes = parts
        .iter()
        .position(|p| attribute(&p.body, "data-progress-start").is_none())
        .unwrap();
    let reply = server.get(&format!("/book/{id}/read?progress=10000")).await;
    let location = reply.header(header::LOCATION);
    assert!(
        !location.contains(&format!("part={}#", notes + 1)),
        "the end of the main text, not the notes: {location}"
    );
}

#[tokio::test]
async fn read_pages_name_the_book_for_reader_views() {
    let lib = TestLibrary::new();
    // No author and a language that is not a tag.
    lib.write(
        "anonymous.fb2",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook><description><title-info><book-title>Anonymous</book-title><lang>Russian, English</lang>
</title-info></description><body><section><p>Text</p></section></body></FictionBook>"#,
    );
    lib.scan();
    let server = lib.server("/", whole());

    let page = server
        .ok(&format!("/book/{}/read", lib.id_of("full.fb2")))
        .await
        .body;
    // The book's language for the text, English for the UI around it.
    assert!(page.contains("<html lang=\"ru\""), "{page}");
    assert!(page.contains("<header class=\"topbar\" lang=\"en\">"));
    assert!(page.contains("id=\"reader-settings\""));
    assert!(page.contains("popover aria-label=\"Reading settings\" lang=\"en\">"));
    // Title and authors as metadata, so reader views do not guess them from the page.
    assert!(page.contains("<meta property=\"og:title\" content=\"Старый маяк\">"));
    assert!(page.contains(
        "<meta name=\"author\" content=\"Сидоров Иван Петрович, The Lighthouse Keeper\">"
    ));
    // An epigraph's author is no byline: no class in the text mentions `author`.
    let text = page.split("<div class=\"text\">").nth(1).unwrap();
    assert!(
        text.contains("class=\"attribution\">Unknown sailor</p>"),
        "{text}"
    );
    assert!(!text.contains("author"), "{text}");

    let anonymous = server
        .ok(&format!("/book/{}/read", lib.id_of("anonymous.fb2")))
        .await
        .body;
    assert!(
        anonymous.contains("<html lang=\"en\""),
        "invalid language dropped"
    );
    assert!(anonymous.contains("<meta property=\"og:title\" content=\"Anonymous\">"));
    assert!(
        !anonymous.contains("<meta name=\"author\""),
        "no empty author"
    );

    // Library pages stay English.
    let card = server
        .ok(&format!("/book/{}", lib.id_of("full.fb2")))
        .await
        .body;
    assert!(card.contains("<html lang=\"en\""));
    assert!(!card.contains("og:title"));
}

#[tokio::test]
async fn the_sidebar_leads_to_the_card_with_title_and_authors_over_the_pager() {
    let lib = TestLibrary::new();
    lib.write(
        "anonymous.fb2",
        br#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook><description><title-info><book-title>Anonymous</book-title><lang>en</lang>
</title-info></description><body><section><p>Text</p></section></body></FictionBook>"#,
    );
    lib.scan();
    let server = lib.server("/", whole());

    let id = lib.id_of("full.fb2");
    let page = server.ok(&format!("/book/{id}/read")).await.body;
    assert!(
        page.contains(&format!(
            "<div class=\"toc-book\"><a class=\"toc-book-link\" href=\"/book/{id}\" title=\"Старый маяк — Сидоров Иван Петрович, The Lighthouse Keeper\"><span class=\"toc-back\" aria-hidden=\"true\">‹</span><span class=\"toc-book-names\"><span class=\"book-title\">Старый маяк</span><span class=\"book-authors\">Сидоров Иван Петрович, The Lighthouse Keeper</span></span></a>"
        )),
        "{page}"
    );

    // No authors: no line for them (hidden and empty, as on the hub until its app
    // fills it in: one markup, tests/reader_markup.rs).
    let anonymous = server
        .ok(&format!("/book/{}/read", lib.id_of("anonymous.fb2")))
        .await
        .body;
    assert!(
        anonymous.contains(
            "<span class=\"book-title\">Anonymous</span><span class=\"book-authors\" hidden></span></span></a>"
        ),
        "{anonymous}"
    );
    assert!(
        anonymous.contains("class=\"toc-book-link\" href=\"/book/"),
        "{anonymous}"
    );
    assert!(anonymous.contains("title=\"Anonymous\">"), "{anonymous}");
    // The pager stands on a line of its own, after the book link.
    let head = page.split("<div class=\"sidebar-head\">").nth(1).unwrap();
    let pager = head
        .find("<div class=\"sidebar-tools\" hidden lang=\"en\">")
        .unwrap();
    assert!(head[..pager].ends_with("</a>\n</div>\n"), "{head}");
}

#[tokio::test]
async fn epub_books_are_read_and_protected_ones_say_why_not() {
    let lib = TestLibrary::new();
    lib.write("war.epub", &common::epub3());
    let mut locked = common::epub3_entries();
    locked.push(("META-INF/license.lcpl", b"{}".to_vec()));
    lib.write("locked.epub", &common::zip(&locked));
    lib.scan();
    let server = lib.server("/", whole());

    let id = lib.id_of("war.epub");
    let card = server.ok(&format!("/book/{id}")).await;
    assert!(card.body.contains(">Read</a>"), "{}", card.body);
    assert!(card.body.contains("<dd>EPUB</dd>"), "the format is shown");
    let page = server.ok(&format!("/book/{id}/read")).await;
    let text = page.text();
    assert!(text.contains("Text with<br>a break"), "{text}");
    assert!(text.contains("<ul id=\"b6\"><li id=\"b7\">"), "{text}");
    assert!(!text.contains("<script"), "{text}");
    let src = text
        .split("<img src=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap()
        .replace("&amp;", "&");
    assert!(
        src.starts_with(&format!("/book/{id}/image/OEBPS%2Fimg%2Fpic.png?v=")),
        "{src}"
    );
    let image = server.ok(&src).await;
    assert_eq!(image.header(header::CONTENT_TYPE), "image/png");
    let parts = server.parts(&format!("/book/{id}/read")).await;
    assert!(parts.last().unwrap().text().contains("Endnote one."));

    let locked = lib.id_of("locked.epub");
    let card = server.ok(&format!("/book/{locked}")).await;
    assert!(card.body.contains("protected by DRM"), "{}", card.body);
    assert!(card.body.contains("Readium LCP"), "{}", card.body);
    assert!(!card.body.contains(">Read</a>"), "no Read button");
    let reply = server.get(&format!("/book/{locked}/read")).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(reply.body.contains("Protected by DRM"), "{}", reply.body);
    assert!(reply.body.contains("Readium LCP"), "{}", reply.body);
    let reply = server
        .get(&format!("/book/{locked}/image/OEBPS%2Fimg%2Fpic.png"))
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

/// The `url()`s of the bundled reading fonts in reader.css (relative to `/assets/`).
fn font_urls(reader_css: &str) -> Vec<String> {
    reader_css
        .split("src: url(\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn reading_fonts_are_served_with_their_licenses() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    // Windows checkouts may embed CRLF line endings.
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    let urls = font_urls(&reader_css);
    // Six fonts with four faces each.
    assert_eq!(urls.len(), 24, "{urls:?}");
    let mut folders = std::collections::BTreeSet::new();
    for url in &urls {
        assert!(url.starts_with("fonts/"), "{url}");
        let font = server.ok(&format!("/assets/{url}")).await;
        assert!(
            font.header(header::CONTENT_TYPE).starts_with("font/"),
            "{url}"
        );
        assert!(font.bytes.len() > 10_000, "{url}");
        folders.insert(url.rsplit_once('/').unwrap().0.to_owned());
    }
    assert_eq!(folders.len(), 6, "{folders:?}");
    // Every font comes with its licence and copyright notice (SIL OFL 1.1).
    for folder in &folders {
        let license = server.ok(&format!("/assets/{folder}/OFL.txt")).await;
        assert!(license.body.contains("SIL Open Font License"), "{folder}");
        assert!(license.body.contains("Copyright"), "{folder}");
        let name = folder.strip_prefix("fonts/").unwrap();
        // Each font has its own family name, a preset and a name in the panel.
        assert!(reader_css.contains(&format!("font-family: \"sg-{name}\";")));
        assert!(
            reader_css.contains(&format!(
                ":root[data-rfont=\"{name}\"] {{\n  --reader-font: \"sg-{name}\", var(--"
            )),
            "{name}"
        );
        assert!(reader_css.contains(&format!(".settings-form .font-{name} {{")));
    }
    let sources = server
        .ok("/assets/fonts/SOURCES.txt")
        .await
        .body
        .replace("\r\n", "\n");
    for folder in &folders {
        let name = folder.strip_prefix("fonts/").unwrap();
        assert!(
            sources.contains(&format!("\n{name}/ ")),
            "{name} in SOURCES.txt"
        );
    }
    // A system font of the same name never stands in for a bundled one, and the
    // system stacks never fetch one.
    assert!(!reader_css.contains("font-family: \"PT Serif\""));
    // The panel's font menu: drawn in the chosen font (reader.js sets its class), each
    // option with its font's class; a font change waits for the font.
    let id = lib.id_of("full.fb2");
    let read = server.ok(&format!("/book/{id}/read")).await;
    assert!(read.body.contains("<fieldset class=\"setting fonts\">"));
    assert!(
        read.body
            .contains("<select name=\"font\" class=\"font-select\" aria-label=\"Font\">")
    );
    for folder in &folders {
        let name = folder.strip_prefix("fonts/").unwrap();
        assert!(
            read.body
                .contains(&format!("<option value=\"{name}\" class=\"font-{name}\">")),
            "{name} in the font menu"
        );
    }
    assert!(!read.body.contains("type=\"radio\" name=\"font\""));
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    for part in [
        "document.fonts.load(`400 1em \"${family}\"`)",
        "document.fonts?.addEventListener(\"loadingdone\"",
        "fontMenu.className = `font-select font-${current.font}`;",
        "bundledFamily(getComputedStyle(option).fontFamily)",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
}

/// Chrome on a touch screen draws the start handle of a selection from a paragraph's
/// first character under the paragraph's last automatic hyphen: reader.js turns the
/// hyphenation of that paragraph off while the selection lasts (Chromium only, from
/// the paragraph's start only) and back on when the selection ends.
#[tokio::test]
async fn a_selection_from_a_paragraphs_start_keeps_its_start_handle() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    // Windows checkouts may embed CRLF line endings.
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    for part in [
        "const startHandleBug = coarse.matches && \"userAgentData\" in navigator;",
        "if (before.toString().trim() !== \"\") {",
        "block.style.hyphens = \"manual\";",
        "block.style.removeProperty(\"hyphens\");",
        "held = { range: range.cloneRange() };\n        keepStartHandle(range);",
        "clearPending();\n    rehyphenate();",
    ] {
        assert!(reader_js.contains(part), "{part} missing in reader.js");
    }
    // The text is hyphenated automatically otherwise.
    let style_css = server
        .ok("/assets/style.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(style_css.contains("hyphens: auto;"));
}

/// Chrome on Android counts `100vh` without its address bar, so a sidebar of that
/// height ended under the screen's edge while the bar was shown and its last items
/// could not be scrolled to: the heights follow the visible screen (`100dvh`, and the
/// narrow screen's fixed sidebar reaches down to `bottom: 0`).
#[tokio::test]
async fn the_sidebar_ends_at_the_visible_screen_edge() {
    let lib = TestLibrary::new();
    let server = lib.server("/", whole());
    // Windows checkouts may embed CRLF line endings.
    let style_css = server
        .ok("/assets/style.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(style_css.contains("  height: calc(100dvh - var(--topbar-height));\n  padding:"));
    assert!(style_css.contains("    bottom: 0;\n    left: 0;\n    z-index: 10;"));
    let reader_css = server
        .ok("/assets/reader.css")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(reader_css.contains("max-height: calc(100dvh - var(--topbar-height) - 1rem);"));
}

/// Another part is shown in the same page by restarting reader.js (Phase 41.1 on the
/// hub, V3 Phase 53.5 in the library): every listener goes with the start's `signal`, so that none of a part
/// left keeps running (a listener of an earlier part would save its place into the new
/// part, or answer a key twice), and every navigation of its own goes through `go`,
/// which assets/parts.js takes within the book.
#[tokio::test]
async fn reader_js_restarts_cleanly() {
    let lib = TestLibrary::new();
    lib.write("full.fb2", FULL);
    lib.scan();
    let id = lib.id_of("full.fb2");
    let server = lib.server("/", whole());
    let reader_js = server
        .ok("/assets/reader.js")
        .await
        .body
        .replace("\r\n", "\n");
    let mut calls = 0;
    for (at, _) in reader_js.match_indices(".addEventListener(") {
        let line_start = reader_js[..at].rfind('\n').map_or(0, |i| i + 1);
        if reader_js[line_start..at].trim_end().ends_with("signal") {
            continue; // The abort itself, and fetch's own signals.
        }
        calls += 1;
        // The end of the call: its closing parenthesis at depth zero.
        let mut depth = 0;
        let mut end = at;
        for (i, ch) in reader_js[at + ".addEventListener".len()..].char_indices() {
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = at + ".addEventListener".len() + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &reader_js[at..=end];
        let tail = &call[call.rfind('}').unwrap_or(0)..];
        assert!(
            call.contains("signal }") || call.contains("signal, ") || tail.contains("signal"),
            "a listener without the start's signal: {}",
            &call[..call.len().min(120)]
        );
    }
    assert!(calls > 90, "{calls} listeners found");
    // Navigations: only `go`'s own fallback sets the address.
    assert_eq!(
        reader_js.matches("window.location.href =").count(),
        1,
        "a navigation outside go"
    );
    assert!(reader_js.contains("window.location.href = href;\n    }\n  }\n"));
    // A link that waited for the position to be saved is not followed once another
    // navigation has taken the reader on (the same link pressed twice loaded the page).
    assert!(
        reader_js.contains(
            "if (signal.aborted) {\n            return;\n          }\n          go(a.href,"
        )
    );
    // It does not start itself: parts.js does, once per part, here and on the hub.
    assert!(!reader_js.contains("shelfgaugeReaderManual"));
    assert_eq!(reader_js.matches("shelfgaugeReaderStart(").count(), 1);
    // The read page has the way between parts, the reader, then what starts them.
    let page = server.ok(&format!("/book/{id}/read")).await.body;
    let at = |name: &str| {
        page.find(&format!("/assets/{name}?v="))
            .unwrap_or_else(|| panic!("{name} is not on the read page"))
    };
    assert!(at("parts.js") < at("reader.js"));
    assert!(at("reader.js") < at("read.js"));
    let read_js = server
        .ok("/assets/read.js")
        .await
        .body
        .replace("\r\n", "\n");
    assert!(read_js.contains("parts.start();"));
    // What it takes from the next part's page is there under these names.
    for name in [
        "class=\"muted part-title\"",
        "class=\"reader-nav\"",
        "class=\"text\"",
        "class=\"annotation-lists\"",
        "class=\"running-title\"",
        "class=\"status-progress\"",
        "class=\"track\"",
        "id=\"tab-find\"",
        "data-tab=\"find\"",
    ] {
        assert!(page.contains(name), "{name} is not on the read page");
    }
    // The abort's cleanup is not a listener of the signal (those go before it fires).
    assert!(
        reader_js
            .contains("signal.addEventListener(\"abort\", () => {\n    for (const fn of cleanups)")
    );
    assert!(reader_js.contains("}, { once: true });\n  // The timers"));
    // The position is saved when a part is left within the page.
    assert!(reader_js.contains("onAbort(leave);"));
}
