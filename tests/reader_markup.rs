//! One reading view (V3 Phase 53.5): the library's read page and the hub's reader app
//! are made of the same partials (`templates/partials/reader_*.html`). This test keeps
//! them together: inside the regions of the reading view, every element's tag, `id`,
//! classes, `data-*` names, `title` and `aria-label` are the same, in order, but for
//! the differences listed in [`ALLOWED`], each with its reason.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use shelfgauge::config::{Config, ReaderConfig, SplitMode};
use shelfgauge::container::ReadLimits;
use shelfgauge::format::Registry;
use shelfgauge::hub::config::HubConfig;
use shelfgauge::hub::{Hub, HubState};
use shelfgauge::library::Library;
use shelfgauge::scanner::{BackgroundScan, ScanProgress, Scanner};
use shelfgauge::storage::books::{all_books, book_by_id};
use shelfgauge::storage::{open_read_pool, open_writer};
use shelfgauge::web::{self, AppState};
use tower::ServiceExt;

const FULL: &[u8] = include_bytes!("fixtures/fb2/full.fb2");

/// A difference the two pages may have.
enum Allowed {
    /// The element (by `.class`, `#id` or `[attr=value]`) is on the hub's page only.
    HubOnly(&'static str, &'static str),
    /// The element is not on the library's page of a book without contents.
    NoContents(&'static str, &'static str),
    /// What is inside the element is not compared.
    Children(&'static str, &'static str),
    /// The attribute of the element is not compared.
    Attribute(&'static str, &'static str, &'static str),
}

/// The intended differences, each with its reason. Anything else that differs fails
/// the test: write a control of the reader in the partials, once.
const ALLOWED: &[Allowed] = &[
    Allowed::HubOnly(
        ".status-unsent",
        "marks and places waiting on the device for the internet: the hub's app only",
    ),
    Allowed::NoContents(
        "[data-tab=toc]",
        "the Contents tab: the library leaves it out for a book without contents, the \
         hub's app removes it once the book is open",
    ),
    Allowed::Children(
        ".text",
        "the part's text: rendered by the library's server, by the hub's app on the device",
    ),
    Allowed::Children(
        ".reader-nav",
        "the neighbouring parts: rendered by the library's server, filled in by hub.js",
    ),
    Allowed::Children(
        ".track",
        "the chapter ticks: rendered by the library's server, filled in by hub.js",
    ),
    Allowed::Attribute(
        ".toc-book-link",
        "title",
        "the book's title and authors: filled in by hub.js (the Bookshelf until then)",
    ),
    Allowed::Attribute(".track", "data-href", "the book's read URL: set by hub.js"),
    Allowed::Attribute(
        ".reader",
        "data-saved-position",
        "the saved position: on the device, set by hub.js",
    ),
    Allowed::Attribute(
        ".reader",
        "data-progress-start",
        "the part's progress: set by hub.js",
    ),
    Allowed::Attribute(
        ".reader",
        "data-progress-end",
        "the part's progress: set by hub.js",
    ),
];

/// The page compared: the library's, or the hub's against a library page of a book
/// with or without contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Library,
    Hub { contents: bool },
}

/// A start tag: its name and attributes in order.
#[derive(Debug, Clone)]
struct Tag {
    name: String,
    attrs: Vec<(String, String)>,
}

impl Tag {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Whether `selector` (`.class`, `#id` or `[attr=value]`) names this element.
    fn matches(&self, selector: &str) -> bool {
        if let Some(pair) = selector.strip_prefix('[') {
            let (name, value) = pair.trim_end_matches(']').split_once('=').unwrap();
            self.attr(name) == Some(value)
        } else if let Some(id) = selector.strip_prefix('#') {
            self.attr("id") == Some(id)
        } else {
            let class = selector.strip_prefix('.').expect(".class or #id");
            self.attr("class")
                .is_some_and(|c| c.split_whitespace().any(|c| c == class))
        }
    }
}

/// A token of the page: a start tag or an end tag.
#[derive(Debug, Clone)]
enum Token {
    Start(Tag),
    End,
}

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// The tags of server-written, well-formed HTML (no scripts or styles in the regions).
fn tokens(html: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix("!--") {
            rest = &after[after.find("-->").expect("closed comment") + 3..];
            continue;
        }
        if rest.starts_with('!') {
            rest = &rest[rest.find('>').unwrap() + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('/') {
            rest = &after[after.find('>').unwrap() + 1..];
            out.push(Token::End);
            continue;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap();
        let name = rest[..name_end].to_ascii_lowercase();
        rest = &rest[name_end..];
        let mut attrs = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix("/>") {
                rest = after;
                break;
            }
            if let Some(after) = rest.strip_prefix('>') {
                rest = after;
                break;
            }
            let attr_end = rest
                .find(|c: char| c.is_whitespace() || c == '=' || c == '>' || c == '/')
                .unwrap();
            let attr = rest[..attr_end].to_ascii_lowercase();
            rest = &rest[attr_end..];
            let value = if let Some(after) = rest.strip_prefix("=\"") {
                let end = after.find('"').unwrap();
                rest = &after[end + 1..];
                after[..end].to_owned()
            } else {
                String::new()
            };
            attrs.push((attr, value));
        }
        let void = VOID.contains(&name.as_str());
        out.push(Token::Start(Tag { name, attrs }));
        if void {
            out.push(Token::End);
        }
    }
    out
}

/// The tokens of the element named by `selector` (its start tag to its end tag), the
/// first one in `tokens`.
fn region<'a>(tokens: &'a [Token], selector: &str) -> &'a [Token] {
    let start = tokens
        .iter()
        .position(|t| matches!(t, Token::Start(tag) if tag.matches(selector)))
        .unwrap_or_else(|| panic!("no {selector}"));
    let mut depth = 0usize;
    for (i, token) in tokens[start..].iter().enumerate() {
        match token {
            Token::Start(_) => depth += 1,
            Token::End => {
                depth -= 1;
                if depth == 0 {
                    return &tokens[start..=start + i];
                }
            }
        }
    }
    panic!("{selector} is not closed");
}

/// The elements of `region` as lines `depth tag #id .classes [data-*] title= aria-label=`,
/// with the [`ALLOWED`] differences taken out (`hub`: the hub's page).
fn signature(region: &[Token], side: Side) -> Vec<String> {
    let mut lines = Vec::new();
    let mut depth = 0usize;
    // While inside an element whose children (or itself) are not compared: its depth.
    let mut skip_below: Option<usize> = None;
    for token in region {
        match token {
            Token::End => {
                depth -= 1;
                if skip_below.is_some_and(|d| depth < d) {
                    skip_below = None;
                }
            }
            Token::Start(tag) => {
                depth += 1;
                if skip_below.is_some_and(|d| depth > d) {
                    continue;
                }
                let hub_only = ALLOWED
                    .iter()
                    .any(|a| matches!(a, Allowed::HubOnly(s, _) if tag.matches(s)));
                let no_contents = side == (Side::Hub { contents: false })
                    && ALLOWED
                        .iter()
                        .any(|a| matches!(a, Allowed::NoContents(s, _) if tag.matches(s)));
                if no_contents {
                    skip_below = Some(depth);
                    continue;
                }
                if hub_only {
                    assert!(
                        side != Side::Library,
                        "{tag:?} is allowed on the hub's page only, but the library's has it"
                    );
                    skip_below = Some(depth);
                    continue;
                }
                if ALLOWED
                    .iter()
                    .any(|a| matches!(a, Allowed::Children(s, _) if tag.matches(s)))
                {
                    skip_below = Some(depth);
                }
                let skipped = |name: &str| {
                    ALLOWED.iter().any(|a| {
                        matches!(a, Allowed::Attribute(s, attr, _) if *attr == name && tag.matches(s))
                    })
                };
                let mut line = format!("{} <{}", depth, tag.name);
                if let Some(id) = tag.attr("id") {
                    line += &format!(" #{id}");
                }
                if let Some(class) = tag.attr("class") {
                    line += &format!(
                        " .{}",
                        class.split_whitespace().collect::<Vec<_>>().join(".")
                    );
                }
                for (name, value) in &tag.attrs {
                    if skipped(name) {
                        continue;
                    }
                    if name.starts_with("data-") {
                        line += &format!(" [{name}]");
                    } else if name == "title" || name == "aria-label" {
                        line += &format!(" {name}={value:?}");
                    }
                }
                lines.push(line);
            }
        }
    }
    lines
}

/// The reading view's regions of a page, in order.
fn regions(page: &str, side: Side) -> Vec<(&'static str, Vec<String>)> {
    let all = tokens(page);
    // The top bar's reader controls: from the search in the book to the theme menu.
    let topbar = region(&all, ".topbar");
    let from = topbar
        .iter()
        .position(|t| matches!(t, Token::Start(tag) if tag.matches(".find-form")))
        .expect("the search in the book");
    let to = topbar
        .iter()
        .position(|t| matches!(t, Token::Start(tag) if tag.matches(".theme-select")))
        .expect("the theme menu");
    let mut out = vec![("top bar", signature(&topbar[from..to], side))];
    for selector in [
        ".sidebar-head",
        ".reader",
        ".running-head",
        ".status-line",
        "#reader-settings",
    ] {
        out.push((selector, signature(region(&all, selector), side)));
    }
    out
}

impl Allowed {
    /// The line naming the difference and its reason.
    fn describe(&self) -> String {
        match self {
            Self::HubOnly(selector, why) => format!("{selector} on the hub only: {why}"),
            Self::NoContents(selector, why) => {
                format!("{selector} not on the library's page of a book without contents: {why}")
            }
            Self::Children(selector, why) => format!("inside {selector}: {why}"),
            Self::Attribute(selector, attr, why) => format!("{selector} [{attr}]: {why}"),
        }
    }
}

/// The regions' differences, as a message; empty when there are none.
fn differences(library: &str, hub: &str) -> String {
    let mut message = String::new();
    let hub_side = Side::Hub {
        contents: library.contains("data-tab=\"toc\""),
    };
    for ((name, lib), (_, hub)) in regions(library, Side::Library)
        .into_iter()
        .zip(regions(hub, hub_side))
    {
        if lib != hub {
            message += &format!("{name} differs:\n  library: {lib:#?}\n  hub: {hub:#?}\n");
        }
    }
    message
}

async fn get(router: &axum::Router, uri: &str, host: &str) -> String {
    let request = Request::get(uri)
        .header(header::HOST, host)
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// A book of one untitled section: no contents.
const PLAIN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook xmlns:l="http://www.w3.org/1999/xlink"><description><title-info>
<book-title>Plain</book-title><lang>en</lang>
</title-info></description><body><section><p>Only text.</p></section></body></FictionBook>"#;

/// The library's read pages of a book with contents, notes and images, and of a book
/// without contents or authors.
async fn library_pages() -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    std::fs::write(dir.path().join("full.fb2"), FULL).unwrap();
    std::fs::write(dir.path().join("plain.fb2"), PLAIN).unwrap();
    let mut conn = open_writer(&library.db_path()).unwrap();
    Scanner {
        library: &library,
        exclude: &[],
        registry: &Registry::with_builtin_formats(),
        reread: false,
        limits: ReadLimits::default(),
        threads: 2,
        progress: &ScanProgress::default(),
        cancel: &AtomicBool::new(false),
    }
    .run(&mut conn)
    .unwrap();
    let id = |title: &str| {
        all_books(&conn)
            .unwrap()
            .into_iter()
            .map(|b| book_by_id(&conn, b.id).unwrap().unwrap())
            .find(|b| b.title == title)
            .unwrap()
            .id
    };
    let (full, plain) = (id("Старый маяк"), id("Plain"));
    let mut config = Config {
        reader: ReaderConfig {
            split: SplitMode::Section,
            ..ReaderConfig::default()
        },
        ..Config::default()
    };
    config.validate().unwrap();
    let pool = open_read_pool(&library.db_path(), 2).unwrap();
    let scan = Arc::new(BackgroundScan::new(library.clone(), Vec::new()));
    let state = AppState::new(library.clone(), &config, pool, Arc::clone(&scan));
    let router = common::local(web::router(state));
    let host = "127.0.0.1:8742";
    let pages = (
        get(&router, &format!("/book/{full}/read"), host).await,
        get(&router, &format!("/book/{plain}/read"), host).await,
    );
    scan.shutdown();
    pages
}

/// The hub's reading view.
async fn hub_page() -> String {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::with_config(dir.path(), HubConfig::default()).unwrap();
    let app = shelfgauge::hub::router(HubState::new(hub))
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
    get(&app, &format!("/r/{}", "0".repeat(32)), "localhost:8743").await
}

#[tokio::test]
async fn the_library_and_the_hub_have_one_reading_view() {
    let ((full, plain), hub) = (library_pages().await, hub_page().await);
    assert!(full.contains("data-tab=\"toc\"") && !plain.contains("data-tab=\"toc\""));
    let allowed: Vec<String> = ALLOWED.iter().map(Allowed::describe).collect();
    let message = differences(&full, &hub) + &differences(&plain, &hub);
    assert!(
        message.is_empty(),
        "{message}\nWrite the reader's markup in templates/partials/reader_*.html; \
         the differences allowed:\n{}",
        allowed.join("\n")
    );
    // Every region has something in it (a wrong selector compares nothing).
    for (name, lines) in regions(&hub, Side::Hub { contents: true }) {
        assert!(lines.len() > 2, "{name}: {lines:?}");
    }
}

#[tokio::test]
async fn a_control_on_one_side_only_is_found() {
    let ((library, _), hub) = (library_pages().await, hub_page().await);
    let button = "<button type=\"button\" class=\"icon-button extra\" title=\"Extra\"></button>";
    for (region, after) in [
        (
            "top bar",
            "<span class=\"aa\" aria-hidden=\"true\">Aa</span>\n  </button>",
        ),
        (".sidebar-head", "<div class=\"tab-pager\">"),
        (".reader", "<header class=\"reader-head\">"),
        (".status-line", "<span class=\"status-progress\">"),
        ("#reader-settings", "<div class=\"settings-foot\">"),
    ] {
        assert_eq!(hub.matches(after).count(), 1, "{after}");
        let changed = hub.replacen(after, &format!("{after}{button}"), 1);
        let message = differences(&library, &changed);
        assert!(
            message.starts_with(&format!("{region} differs")),
            "{region}: {message}"
        );
    }
    // An attribute of a control changed on one side is found too.
    let changed = library.replacen("title=\"Focus mode (f)\"", "title=\"Focus (f)\"", 1);
    assert!(differences(&changed, &hub).starts_with("top bar differs"));
    // An element allowed on the hub only is not allowed on the library's side.
    let status = "<span class=\"status-progress\">";
    let changed = library.replacen(
        status,
        &format!("<span class=\"status-unsent\" hidden></span>{status}"),
        1,
    );
    let caught = std::panic::catch_unwind(|| differences(&changed, &hub));
    assert!(caught.is_err(), "the hub's own mark on the library's page");
}
