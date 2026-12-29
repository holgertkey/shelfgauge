//! The Dashboard (V3 Phase 56.2), the admins' tab: what waits for a decision, the state
//! of the library, its hub and its people, and the maintenance; the settings keep what
//! is set once. A card has a few facts and links; forms and lists are on pages of their
//! own ([`super::readers`], [`super::letters`], [`super::dashboard_hub`], [`log`]).
//!
//! The page never waits for the hub: it shows what was last heard, with its time
//! ([`crate::web::hub_state`]), and asks in the background when that is old.

use std::path::Path;

use askama::Template;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::dashboard_hub::{days_left, of, size, used_library};
use super::figures::{count, file_size};
use super::{date, date_time, render};
use crate::annotations::{attach, now};
use crate::hub_client::store::HubLibrary;
use crate::hub_client::{access, library_keys};
use crate::profiles::admin_log;
use crate::storage::books::{count_books, library_size};
use crate::storage::scans::last_scan;
use crate::web::hub_state::{self, KeptHub, Waiting};
use crate::web::layout::{Layout, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

/// How long an act of the hub's operator counts as needing attention.
const RECENT_NOTICE: i64 = 7 * 86_400;

/// Something that needs attention.
struct Attention {
    text: String,
    /// The link's text, e.g. "Review".
    link: &'static str,
    href: String,
}

/// The card of the library's hub.
struct HubCard {
    /// `@mylib`.
    handle: String,
    facts: Vec<String>,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardPage {
    layout: Layout,
    notices: Vec<(&'static str, String)>,
    attention: Vec<Attention>,
    scan_running: bool,
    /// "12 480 books · 96 GB".
    library: String,
    last_scan: String,
    /// The library on its hub; none without one.
    hub: Option<HubCard>,
    /// "2 profiles on this computer · 1 person through the hub".
    people: String,
    /// "5 people have access".
    access: String,
    on_request: bool,
    /// It gives the catalog to anyone who asks.
    automatic: bool,
    log: Vec<LogView>,
}

/// The query of `GET /dashboard`: the maintenance action just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Done {
    /// `reread`, `busy`, `cache` or `export`.
    done: Option<String>,
    /// Its count (files removed, annotations exported).
    n: Option<u64>,
    /// Its second count (export files).
    books: Option<u64>,
}

/// The notices for what was just done (the query of a redirect): kind and text.
fn done_notices(done: &Done) -> Vec<(&'static str, String)> {
    let mut notices = Vec::new();
    let n = done.n.unwrap_or(0);
    match done.done.as_deref() {
        Some("reread") => notices.push((
            "ok",
            "Re-reading all books: the progress is shown above.".to_owned(),
        )),
        Some("busy") => notices.push((
            "info",
            "A scan is already running; try again when it has finished.".to_owned(),
        )),
        Some("cache") => notices.push((
            "ok",
            format!(
                "The content cache was cleared ({} removed). Books are parsed again when \
                 they are opened.",
                count(n, "file", "files")
            ),
        )),
        Some("export") => notices.push((
            "ok",
            format!(
                "Exported {} of {} to .shelfgauge/annotations/.",
                count(n, "annotation", "annotations"),
                count(done.books.unwrap_or(0), "book", "books")
            ),
        )),
        _ => {}
    }
    notices
}

/// What the page reads from the user data.
struct People {
    profiles: String,
    with_access: usize,
    on_request: bool,
    automatic: bool,
    waiting: Waiting,
    log: Vec<LogView>,
}

fn people(state: &AppState, conn: &rusqlite::Connection) -> Result<People, AppError> {
    Ok(People {
        profiles: super::settings::profile_count(conn)?,
        with_access: access::grants(conn)?
            .iter()
            .filter(|g| g.state == "granted")
            .count(),
        on_request: library_keys::card_text(conn)?.on_request,
        automatic: access::automatic(conn)?,
        waiting: state.count_waiting(conn)?,
        log: log_views(conn, admin_log::SHOWN_SHORT)?,
    })
}

/// What the hub said last that needs attention.
fn hub_attention(library: &HubLibrary, kept: &KeptHub, href: &str) -> Vec<Attention> {
    let item = |text: String, link| Attention {
        text,
        link,
        href: href.to_owned(),
    };
    let mut list = Vec::new();
    let suspended = kept.state.as_ref().is_some_and(|(s, _)| s.suspended);
    if suspended {
        list.push(item(
            "The hub's operator suspended this library: nothing new reaches the hub.".to_owned(),
            "Why",
        ));
    }
    if let Some(at) = library.unused_delete_at {
        list.push(item(
            format!(
                "Nobody has used the library on the hub yet: it will be deleted there on {}.",
                date(at)
            ),
            "Details",
        ));
    }
    if let Some(notice) = &kept.notice {
        list.push(item(
            format!(
                "From the hub's operator ({}): {}",
                date(notice.at),
                notice.text
            ),
            "Details",
        ));
    }
    let since = now() - RECENT_NOTICE;
    // The suspension in force has its own line.
    let recent = kept.state.as_ref().map_or(0, |(s, _)| {
        (s.notices.iter())
            .filter(|n| n.at > since && !(suspended && n.kind == "suspended"))
            .count()
    });
    if recent > 0 {
        list.push(item(
            format!(
                "The hub's operator did something about this library ({} in the last 7 days).",
                count(recent as u64, "notice", "notices")
            ),
            "Read",
        ));
    }
    list
}

/// The facts of the hub's card.
fn hub_facts(kept: &KeptHub) -> Vec<String> {
    let mut facts = Vec::new();
    match &kept.state {
        Some((state, at)) => {
            facts.push(format!(
                "Stored: {}",
                of(size(state.usage.bytes), state.quotas.max_bytes, size)
            ));
            if let Some((_, until)) = kept.new_until() {
                facts.push(format!("New library: {}", days_left(until)));
            }
            facts.push(format!(
                "As of {}{}",
                date_time(*at),
                if kept.failed {
                    "; the hub could not be reached since"
                } else {
                    ""
                }
            ));
        }
        None if kept.failed => facts.push("The hub could not be reached.".to_owned()),
        None => facts.push("The hub is being asked: the figures come in a moment.".to_owned()),
    }
    facts
}

/// `GET /dashboard` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<Done>, QueryRejection>,
) -> Result<Response, AppError> {
    let done = query.map(|Query(done)| done).unwrap_or_default();
    let mode = SidebarMode::from_headers(&headers);
    let library = used_library(&state).await?;
    let people = super::profiles::user(&state, people).await?;
    let kept = library.as_ref().map(|library| {
        hub_state::ask_if_old(&state, library);
        state.kept_hub(library)
    });
    let urls = state.urls().clone();
    let mut attention = match (&library, &kept) {
        (Some(library), Some(kept)) => hub_attention(library, kept, &urls.dashboard_hub()),
        _ => Vec::new(),
    };
    let Waiting { requests, letters } = people.waiting;
    if requests > 0 {
        attention.push(Attention {
            text: format!(
                "{} for the catalog",
                count(requests as u64, "request", "requests")
            ),
            link: "Review",
            href: urls.dashboard_readers(),
        });
    }
    if letters > 0 {
        attention.push(Attention {
            text: format!(
                "{} without a reply",
                count(letters as u64, "conversation", "conversations")
            ),
            link: "Open",
            href: urls.dashboard_letters(),
        });
    }
    let s = state.clone();
    let (books, bytes, scan, about_books, sidebar) = state
        .db(move |conn| {
            Ok((
                count_books(conn)?,
                library_size(conn)?,
                last_scan(conn)?,
                super::library::books_attention(&s, conn)?,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            ))
        })
        .await?;
    attention.extend(about_books.into_iter().map(|(text, href)| Attention {
        text,
        link: "Show",
        href,
    }));
    let page = DashboardPage {
        layout: Layout::new(&state, &current, "Dashboard", sidebar).in_section(Section::Dashboard),
        notices: done_notices(&done),
        attention,
        scan_running: state.scan().is_running(),
        library: format!("{} · {}", count(books, "book", "books"), file_size(bytes)),
        last_scan: scan.map_or_else(|| "never".to_owned(), |s| date_time(s.finished_at)),
        hub: library.zip(kept).map(|(library, kept)| HubCard {
            handle: format!("@{}", library.handle),
            facts: hub_facts(&kept),
        }),
        people: people.profiles,
        access: match people.with_access {
            0 => "No one has access".to_owned(),
            n => format!("{} access", count(n as u64, "person has", "people have")),
        },
        on_request: people.on_request,
        automatic: people.automatic,
        log: people.log,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

#[derive(Template)]
#[template(path = "dashboard_log.html")]
struct LogPage {
    layout: Layout,
    log: Vec<LogView>,
}

/// An entry of the admin log as the page shows it.
struct LogView {
    at: String,
    who: String,
    text: String,
}

impl LogView {
    fn of(e: admin_log::Entry) -> Self {
        let who = match (e.name, e.profile) {
            (Some(name), _) => name,
            (None, Some(id)) => format!("Profile {} (deleted)", id.0),
            (None, None) => "The command line".to_owned(),
        };
        let text = admin_log::Act::text(&e.act).to_owned();
        Self {
            at: super::date_time(e.at),
            who,
            text: if e.detail.is_empty() {
                text
            } else {
                format!("{text}: {}", e.detail)
            },
        }
    }
}

/// The newest `limit` entries of the admin log.
fn log_views(conn: &rusqlite::Connection, limit: usize) -> Result<Vec<LogView>, AppError> {
    Ok(admin_log::recent(conn, limit)?
        .into_iter()
        .map(LogView::of)
        .collect())
}

/// `GET /dashboard/log` (admin): the admin log (V3 Phase 53.4).
pub(crate) async fn log(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    let log = super::profiles::user(&state, |_, conn| log_views(conn, admin_log::SHOWN)).await?;
    let s = state.clone();
    let layout = state
        .db(move |conn| {
            Ok(Layout::new(
                &s,
                &current,
                "Admin log",
                sidebar::build(conn, &s, mode, &Focus::None)?,
            )
            .in_section(Section::Dashboard))
        })
        .await?;
    let page = LogPage { layout, log };
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

/// `POST /dashboard/reread` (admin): starts a scan that parses every book again.
pub(crate) async fn reread(State(state): State<AppState>) -> Redirect {
    let done = if state.scan().start_reread() {
        tracing::info!("re-reading all books");
        "reread"
    } else {
        "busy"
    };
    Redirect::to(&format!("{}?done={done}", state.urls().dashboard()))
}

/// `POST /dashboard/content-cache` (admin): removes the cached book content (covers
/// are kept); books are parsed again when they are opened.
pub(crate) async fn clear_content_cache(
    State(state): State<AppState>,
) -> Result<Redirect, AppError> {
    let dir = state.library().content_dir();
    let removed = crate::web::blocking(move || clear_dir(&dir)).await?;
    state.forget_loaded_books();
    tracing::info!(removed, "content cache cleared");
    Ok(Redirect::to(&format!(
        "{}?done=cache&n={removed}",
        state.urls().dashboard()
    )))
}

/// Removes the files below `dir`, leaving the directories (a book opened meanwhile may
/// be storing its content); returns the number removed.
fn clear_dir(dir: &Path) -> u64 {
    let mut removed = 0;
    for entry in walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if entry.file_type().is_file() {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(
                    file = ?entry.file_name(),
                    error = %e,
                    "cannot remove a content cache file"
                ),
            }
        }
    }
    removed
}

/// `POST /dashboard/export` (admin): writes the Markdown export of all annotations
/// (`shelfgauge annotations export`).
pub(crate) async fn export(State(state): State<AppState>) -> Result<Redirect, AppError> {
    let summary = state
        .user_db(|state, index| {
            Ok(attach::export_all(
                index,
                &state.userdata().lock(),
                state.exporter(),
                None,
            )?)
        })
        .await?;
    tracing::info!(
        annotations = summary.annotations,
        books = summary.files,
        "exported the annotations"
    );
    Ok(Redirect::to(&format!(
        "{}?done=export&n={}&books={}",
        state.urls().dashboard(),
        summary.annotations,
        summary.files
    )))
}
