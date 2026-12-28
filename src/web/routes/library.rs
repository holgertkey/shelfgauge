//! Library pages: the Bookshelf, Explore, the author index, an author, a folder, the unreadable books.

use askama::Template;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};

use super::figures::{count, file_size};
use super::{BookRow, Params, Row, parse_id, render};
use crate::cache::covers;
use crate::hub_client::store::{self as hub_store, HubAccount};
use crate::hub_client::vault;
use crate::profiles::ProfileId;
use crate::storage::authors::{
    AuthorSummary, author_by_id, books_by_author, count_authors, list_authors,
};
use crate::storage::books::{
    count_books, count_unreadable, failed_books, library_size, protected_books, recent_books,
};
use crate::storage::folders::{FolderKind, FolderPath, folder_children};
use crate::web::layout::{Layout, PageLink, Pager, Paging, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

/// The number of newest books on Explore.
const RECENT_BOOKS: u32 = 8;

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage {
    layout: Layout,
    books: u64,
    /// "Currently reading".
    reading: Vec<super::annotations::ReadingItem>,
    /// "On the shelf": the books sent to the person's devices, without those above.
    shelf: Vec<super::shelf::ShelfCard>,
    /// "Family is reading" (other profiles that share their activity).
    family: Vec<super::annotations::FamilyItem>,
}

#[derive(Template)]
#[template(path = "explore.html")]
struct ExplorePage {
    layout: Layout,
    /// The library folder; not shown on other devices (a path of this computer).
    root: Option<String>,
    books: u64,
    /// "12 345 books · 2 345 authors · 4.2 GB".
    summary: String,
    /// "Recently added".
    recent: Vec<RecentCard>,
    /// The parts of the notice about books that need attention: text and link.
    attention: Vec<(String, String)>,
    /// What an admin sets up for reading elsewhere.
    steps: Option<NextSteps>,
}

/// Next steps, at the end of Explore for admins (V3 Phase 56.10).
struct NextSteps {
    steps: Vec<Step>,
}

/// One of the next steps.
struct Step {
    done: bool,
    title: &'static str,
    text: &'static str,
    href: String,
}

impl NextSteps {
    fn done(&self) -> usize {
        self.steps.iter().filter(|s| s.done).count()
    }

    /// The steps with what this library knows of them; the hub is not asked.
    fn load(state: &AppState, profile: ProfileId) -> Result<Self, AppError> {
        let (on_hub, account, code) = {
            let user = state.userdata().lock();
            (
                hub_store::library(&user)?.is_some(),
                hub_store::account(&user, profile)?.filter(HubAccount::on_hub),
                vault::made_at(&user)?.is_some(),
            )
        };
        let urls = state.urls();
        let known = (account.as_ref().and_then(|a| a.account))
            .map(|id| state.hub_secrets(id))
            .unwrap_or_default();
        let here = account.as_ref().is_some_and(|a| a.device.is_some());
        let phone = (account.as_ref()).is_some_and(|a| a.devices > u32::from(here));
        Ok(Self {
            steps: vec![
                Step {
                    done: on_hub,
                    title: "Put the library on a hub",
                    text: "your phone gets books and notes through it, also when this computer \
                           is off. Books go there encrypted, and only when you send them.",
                    href: urls.settings_hub(),
                },
                Step {
                    done: phone,
                    title: "Pair your phone",
                    text: "scan a code with its camera.",
                    href: urls.profile_devices(),
                },
                Step {
                    // An account that does not live on this computer came with an invite,
                    // which asks for a password.
                    done: known.has_password == Some(true) || (account.is_some() && !here),
                    title: "Set your hub password",
                    text: "with it you sign in on any other device.",
                    href: format!("{}#hub-password", urls.my_profile()),
                },
                Step {
                    done: known.has_recovery == Some(true),
                    title: "Make your recovery code",
                    text: "it brings your notes back if you forget the password or lose every \
                           device.",
                    href: format!("{}#hub-recovery", urls.my_profile()),
                },
                Step {
                    done: on_hub && code,
                    title: "Make the library's recovery code",
                    text: "it brings the library back on the hub if this computer is lost.",
                    href: format!("{}#hub-recovery", urls.settings_hub()),
                },
            ],
        })
    }
}

/// A book in the "Recently added" row.
struct RecentCard {
    title: String,
    authors: String,
    href: String,
    cover: Option<String>,
}

/// `GET /`: the Bookshelf, or `303` to Explore while it is empty: a new library opens
/// on what it has (V3 Phase 56.10).
pub(crate) async fn home(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let page = shelf_page(&state, &current, &headers).await?;
    if page.reading.is_empty() && page.shelf.is_empty() && page.family.is_empty() {
        return Ok(Redirect::to(&state.urls().explore()).into_response());
    }
    Ok(render(&page)?.into_response())
}

/// `GET /bookshelf`: the Bookshelf, also an empty one.
pub(crate) async fn bookshelf(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Html<String>, AppError> {
    render(&shelf_page(&state, &current, &headers).await?)
}

/// The Bookshelf, what the person reads (V3 Phase 53.7).
async fn shelf_page(
    state: &AppState,
    current: &CurrentProfile,
    headers: &HeaderMap,
) -> Result<HomePage, AppError> {
    let mode = SidebarMode::from_headers(headers);
    let profile = current.id();
    let several = current.several();
    let viewer = current.clone();
    let (books, reading, shelf, family, sidebar) = state
        .user_db(move |state, index| {
            let mut reading = super::annotations::reading_list(state, profile, index)?;
            super::shelf::mark_reading(state, &viewer, &mut reading)?;
            let shelf = super::shelf::cards(state, profile, index, &reading)?;
            let family = if several {
                super::annotations::family_reading(state, profile, index)?
            } else {
                Vec::new()
            };
            let sidebar = sidebar::build(index, state, mode, &Focus::None)?;
            Ok((count_books(index)?, reading, shelf, family, sidebar))
        })
        .await?;
    Ok(HomePage {
        layout: Layout::new(state, current, "Bookshelf", sidebar).in_section(Section::Bookshelf),
        books,
        reading,
        shelf,
        family,
    })
}

/// The books that need attention (unreadable, protected, identical copies): text and
/// link.
pub(super) fn books_attention(
    state: &AppState,
    conn: &rusqlite::Connection,
) -> Result<Vec<(String, String)>, AppError> {
    let urls = state.urls();
    let (errors, protected) = count_unreadable(conn)?;
    let identical = state.identical_copies(conn)?.identical_groups;
    let mut attention = Vec::new();
    if errors > 0 {
        attention.push((
            format!("{} could not be read", count(errors, "book", "books")),
            urls.errors(),
        ));
    }
    if protected > 0 {
        let verb = if protected == 1 { "is" } else { "are" };
        attention.push((
            format!(
                "{} {verb} protected by DRM",
                count(protected, "book", "books")
            ),
            format!("{}#protected", urls.errors()),
        ));
    }
    if identical > 0 {
        let verb = if identical == 1 { "has" } else { "have" };
        attention.push((
            format!(
                "{} {verb} identical copies",
                count(identical, "book", "books")
            ),
            urls.duplicates(false, 1),
        ));
    }
    Ok(attention)
}

/// `GET /explore`: the library overview; what needs attention only for those without the
/// Dashboard (V3 Phase 56.2).
pub(crate) async fn explore(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Html<String>, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    // Those with the Dashboard have it there.
    let dashboard = current.admin_here(&state);
    let profile = current.id();
    let (books, authors, size, attention, recent, steps, sidebar) = state
        .db(move |conn| {
            let attention = if dashboard {
                Vec::new()
            } else {
                books_attention(&s, conn)?
            };
            Ok((
                count_books(conn)?,
                count_authors(conn, "")?,
                library_size(conn)?,
                attention,
                recent_books(conn, RECENT_BOOKS)?,
                dashboard
                    .then(|| NextSteps::load(&s, profile))
                    .transpose()?,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            ))
        })
        .await?;
    let urls = state.urls();
    render(&ExplorePage {
        layout: Layout::new(&state, &current, "Explore", sidebar).in_section(Section::Explore),
        root: (!current.remote).then(|| state.library().root().display().to_string()),
        books,
        summary: format!(
            "{} · {} · {}",
            count(books, "book", "books"),
            count(authors, "author", "authors"),
            file_size(size)
        ),
        recent: recent
            .into_iter()
            .map(|book| RecentCard {
                href: urls.book(book.id),
                cover: book
                    .cover_mime
                    .as_deref()
                    .and_then(covers::known_mime)
                    .map(|_| urls.cover(book.id, book.updated_at)),
                title: book.title,
                authors: book.authors,
            })
            .collect(),
        attention,
        steps,
    })
}

#[derive(Template)]
#[template(path = "errors.html")]
struct ErrorsPage {
    layout: Layout,
    failed: Vec<UnreadableBook>,
    protected: Vec<UnreadableBook>,
}

/// A book on the errors page.
struct UnreadableBook {
    /// The path relative to the library root.
    path: String,
    href: String,
    /// Why it cannot be read.
    reason: String,
}

/// `GET /errors`: the books that could not be read, and those protected by DRM (the
/// web version of `shelfgauge errors`).
pub(crate) async fn errors(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Html<String>, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    let (failed, protected, sidebar) = state
        .db(move |conn| {
            Ok((
                failed_books(conn)?,
                protected_books(conn)?,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            ))
        })
        .await?;
    let urls = state.urls();
    render(&ErrorsPage {
        layout: Layout::new(&state, &current, "Books that could not be read", sidebar)
            .in_section(Section::Explore),
        failed: failed
            .into_iter()
            .map(|book| UnreadableBook {
                href: urls.book(book.id),
                path: book.path,
                reason: book.message,
            })
            .collect(),
        protected: protected
            .into_iter()
            .map(|book| UnreadableBook {
                href: urls.book(book.id),
                path: book.path,
                reason: book.drm,
            })
            .collect(),
    })
}

/// `GET <base_path>` without the trailing slash: redirects to the Bookshelf.
pub(crate) async fn to_home(State(state): State<AppState>) -> Redirect {
    Redirect::temporary(&state.urls().home())
}

#[derive(Template)]
#[template(path = "authors.html")]
struct AuthorsPage {
    layout: Layout,
    prefix: String,
    authors: Vec<AuthorLink>,
    pager: Option<Pager>,
}

/// An author in the author index.
struct AuthorLink {
    name: String,
    href: String,
    count: u64,
}

/// `GET /authors?q=&page=`: the author index, filtered by a name prefix.
pub(crate) async fn authors(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<Params>, QueryRejection>,
) -> Result<Html<String>, AppError> {
    let params = Params::from(query);
    let prefix = params.q.trim().to_owned();
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    let (paging, authors, sidebar) = {
        let prefix = prefix.clone();
        let page = params.page();
        state
            .db(move |conn| {
                let paging = Paging::new(page, count_authors(conn, &prefix)?, s.page_size());
                let authors = list_authors(conn, &prefix, paging.limit, paging.offset())?;
                Ok((
                    paging,
                    authors,
                    sidebar::build(conn, &s, mode, &Focus::None)?,
                ))
            })
            .await?
    };
    let urls = state.urls();
    render(&AuthorsPage {
        pager: paging.pager(|n| PageLink {
            href: urls.authors(&prefix, n),
            src: String::new(),
        }),
        layout: Layout::new(&state, &current, "Authors", sidebar).in_section(Section::Explore),
        prefix,
        authors: authors
            .into_iter()
            .map(|a: AuthorSummary| AuthorLink {
                href: urls.author(a.id),
                name: a.display_name,
                count: a.book_count,
            })
            .collect(),
    })
}

#[derive(Template)]
#[template(path = "author.html")]
struct AuthorPage {
    layout: Layout,
    name: String,
    count: u64,
    rows: Vec<Row>,
    empty: &'static str,
}

/// `GET /author/{id}`: an author's books, grouped by series.
pub(crate) async fn author(
    State(state): State<AppState>,
    current: CurrentProfile,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Html<String>, AppError> {
    let id = parse_id(&id)?;
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    let (author, books, sidebar) = state
        .db(move |conn| {
            let author = author_by_id(conn, id)?.ok_or(AppError::NotFound)?;
            Ok((
                author,
                books_by_author(conn, id)?,
                sidebar::build(conn, &s, mode, &Focus::Author(id))?,
            ))
        })
        .await?;
    let urls = state.urls();
    let mut rows = Vec::new();
    let mut series: Option<String> = None;
    for book in books {
        let name = book.series.as_ref().map(|s| s.name.clone());
        if name != series {
            rows.push(Row::Heading(
                name.clone().unwrap_or_else(|| "Other books".to_owned()),
            ));
            series = name;
        }
        rows.push(Row::Book(BookRow::new(urls, book)));
    }
    render(&AuthorPage {
        layout: Layout::new(&state, &current, author.display_name.clone(), sidebar)
            .in_section(Section::Explore),
        name: author.display_name,
        count: author.book_count,
        rows,
        empty: "No books.",
    })
}

/// A sub-folder in the main area.
struct FolderLink {
    name: String,
    href: String,
    count: u64,
    kind: &'static str,
}

#[derive(Template)]
#[template(path = "folder.html")]
struct FolderPage {
    layout: Layout,
    name: String,
    crumbs: Vec<(String, String)>,
    folders: Vec<FolderLink>,
    rows: Vec<Row>,
    empty: &'static str,
    pager: Option<Pager>,
    showcase: Option<super::showcase::Control>,
}

/// `GET /folder?path=` or `?zip=&in=`: a folder's sub-folders and books.
pub(crate) async fn folder(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<Params>, QueryRejection>,
) -> Result<Html<String>, AppError> {
    let params = Params::from(query);
    let folder = params.folder();
    let page = params.page();
    let saved = params.showcase.as_deref() == Some("saved");
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    let target = folder.clone();
    let viewer = current.clone();
    let (paging, listing, sidebar, showcase) = state
        .db(move |conn| {
            let limit = s.page_size();
            let first = folder_children(conn, &target, limit, 0)?;
            let is_root = target == FolderPath::Dir(String::new());
            if !is_root && first.folders.is_empty() && first.book_total == 0 {
                return Err(AppError::NotFound);
            }
            let paging = Paging::new(page, first.book_total, limit);
            let listing = if paging.page == 1 {
                first
            } else {
                folder_children(conn, &target, limit, paging.offset())?
            };
            let showcase = super::showcase::control(&s, &viewer, conn, &target, saved)?;
            let sidebar = sidebar::build(conn, &s, mode, &Focus::Folder(target))?;
            Ok((paging, listing, sidebar, showcase))
        })
        .await?;

    let urls = state.urls();
    let crumbs: Vec<(String, String)> = sidebar::ancestors(&folder)
        .into_iter()
        .map(|path| (folder_name(&path), urls.folder(&path, 1)))
        .collect();
    let name = folder_name(&folder);
    render(&FolderPage {
        layout: Layout::new(&state, &current, name.clone(), sidebar).in_section(Section::Explore),
        name,
        crumbs,
        folders: listing
            .folders
            .into_iter()
            .map(|entry| FolderLink {
                href: urls.folder(&entry.path, 1),
                name: entry.name,
                count: entry.book_count,
                kind: match entry.kind {
                    FolderKind::Archive => "archive",
                    FolderKind::Directory | FolderKind::ArchiveDirectory => "folder",
                },
            })
            .collect(),
        rows: listing
            .books
            .into_iter()
            .map(|book| Row::Book(BookRow::new(urls, book)))
            .collect(),
        empty: "No books here.",
        pager: paging.pager(|n| PageLink {
            href: urls.folder(&folder, n),
            src: String::new(),
        }),
        showcase,
    })
}

/// The last segment of a folder path; "Library" for the root.
fn folder_name(folder: &FolderPath) -> String {
    let path = match folder {
        FolderPath::Dir(dir) => dir.as_str(),
        FolderPath::Archive { archive, inner } if inner.is_empty() => archive.as_str(),
        FolderPath::Archive { inner, .. } => inner.as_str(),
    };
    match path.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "Library".to_owned(),
    }
}
