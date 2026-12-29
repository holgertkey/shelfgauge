//! Dashboard → Readers from other libraries (V3 Phase 50; on Settings until V3 Phase
//! 56.2): the requests for the
//! library's catalog with **Allow**, **Decline** and **Block**, the people with access
//! and **Remove access**, the blocked accounts and **Unblock**. A click only records
//! the decision; the library's next round carries it out on the hub
//! ([`crate::hub_client::access`]). The requester's address is always shown next to
//! the name they gave (S18); their message is shown as text.
//!
//! Each access says who gave it, and whether books go with it; **Allow books** (V3 Phase
//! 56.4) gives a person with the catalog only the right to ask for them, at once.
//!
//! **Trusted libraries** (V3 Phase 56.4): beside a request or a person with access
//! **Trust** takes their library into the list; the list changes what its people get and
//! ends the trust, keeping or removing the access it gave. The rules themselves run in
//! the library's round ([`access::screen`]).
//!
//! **Change audience key** (V3 Phase 51, [`crate::hub_client::audience`]) is offered
//! with the people with access, and suggested after **Remove access**; it too is
//! carried out in the next round.
//!
//! The copies shared on the hub now (V3 Phase 52, [`crate::hub_client::sharing`]) are
//! listed; the sharing itself is set on Settings → Hub ([`super::hub_settings`]).

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{date, render};
use crate::annotations::now;
use crate::hub::AccountId;
use crate::hub_client::ClientError;
use crate::hub_client::access::{self, Decision, Level, Origin};
use crate::hub_client::audience;
use crate::hub_client::auto_letters;
use crate::hub_client::elsewhere;
use crate::hub_client::library_keys;
use crate::hub_client::sharing;
use crate::hub_client::store::HubLibrary;
use crate::profiles::admin_log;
use crate::web::layout::{Layout, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState, blocking};

const TITLE: &str = "Readers from other libraries";

/// A request as the page shows it.
struct RequestView {
    /// When **Tell us more** was asked (V3 Phase 55).
    asked_more: Option<String>,
    id: String,
    name: String,
    address: String,
    message: Option<String>,
    written: String,
    expires: String,
    /// What waits to be carried out ("Allowing…").
    pending: Option<&'static str>,
    has_access: bool,
    /// Why it waits though a rule could have answered it.
    why: Option<&'static str>,
    /// The requester's library, offered for **Trust**; `None` when trusted.
    trust: Option<String>,
    /// They are of another hub: no letter reaches them yet, so no **Tell us more**.
    elsewhere: bool,
}

/// A person with access.
struct GrantView {
    account: String,
    name: String,
    address: String,
    /// "since 3 Dec 2026", or what waits.
    state: String,
    /// Who gave it.
    origin: &'static str,
    /// Remove access is offered.
    removable: bool,
    /// They have the catalog only: Allow books is offered.
    catalog_only: bool,
    /// Their library, offered for **Trust**; `None` when trusted.
    trust: Option<String>,
}

/// A trusted library.
struct TrustedView {
    library: String,
    address: String,
    since: String,
    /// Its people get books too.
    books: bool,
    /// How many have access because of it.
    grants: usize,
}

/// A blocked account.
struct BlockView {
    account: String,
    address: String,
    since: String,
    unblocking: bool,
}

#[derive(Template)]
#[template(path = "dashboard_readers.html")]
struct ReadersPage {
    layout: Layout,
    notice: Option<String>,
    /// Why the address typed was not trusted, with what was typed.
    error: Option<String>,
    typed: TypedTrust,
    /// The hub's name in addresses.
    host: String,
    /// The library is on a hub.
    on_hub: bool,
    on_request: bool,
    /// It gives the catalog to anyone who asks.
    automatic: bool,
    requests: Vec<RequestView>,
    grants: Vec<GrantView>,
    blocks: Vec<BlockView>,
    trusted: Vec<TrustedView>,
    /// The most people of one trusted library let in without an admin.
    trusted_cap: u32,
    action: String,
    hub_settings_action: String,
    letters_action: String,
    /// Change audience key is offered: someone has access and no change waits.
    audience_changeable: bool,
    /// A change of the audience key waits or is under way.
    audience_changing: bool,
    /// Just removed someone: Change audience key is suggested.
    suggest_change: bool,
    /// The copies on the hub now: title, authors, until.
    shared_now: Vec<(String, String, String)>,
    /// Whether **Tell us more** is on.
    tell_more: bool,
    auto_letters_action: String,
}

/// The form of a library to trust by its address, as typed.
#[derive(Default)]
struct TypedTrust {
    address: String,
    /// The level **Catalog and books**.
    books: bool,
}

/// The query of `GET /dashboard/readers`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ReadersDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "decided" => {
                "Noted: the library sends the answer with its next sync (within a minute or \
                 so)."
            }
            "removed" => "Noted: the access ends with the library's next sync; the person is told.",
            "trusted" => {
                "Noted: new requests from people of that library are answered without you, \
                 with the library's next sync."
            }
            "level" => "Changed what people of that library get.",
            "untrusted" => {
                "The library is not trusted any more: you decide on its people's new requests."
            }
            "untrusted-removed" => {
                "The library is not trusted any more; the access given because of it ends with \
                 the library's next sync."
            }
            "books" => "They may ask for books too, from now on.",
            "audience" => {
                "Noted: the new audience key goes to everyone with access with the library's \
                 next sync; their catalog of this library is then sealed again under it."
            }
            "unblocked" => "Noted: the hub takes their requests again after the next sync.",
            "asked-more" => {
                "Noted: the letter goes out with the library's next sync. The request keeps \
                 waiting; the answer comes to Letters."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// `GET /settings/readers`, the address until 0.27: `303` to `/dashboard/readers` with
/// the same query.
pub(crate) async fn old_page(State(state): State<AppState>, uri: axum::http::Uri) -> Redirect {
    let target = state.urls().dashboard_readers();
    Redirect::to(&match uri.query() {
        Some(query) => format!("{target}?{query}"),
        None => target,
    })
}

/// `GET /dashboard/readers` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Query<ReadersDone>,
) -> Result<Response, AppError> {
    show(&state, &current, &headers, query.done.as_deref(), None).await
}

/// The page, after `done`, or with the address typed and why it was `refused`.
async fn show(
    state: &AppState,
    current: &CurrentProfile,
    headers: &HeaderMap,
    done: Option<&str>,
    refused: Option<(TypedTrust, String)>,
) -> Result<Response, AppError> {
    let mode = SidebarMode::from_headers(headers);
    let library = super::hub::hub_library(state).await?;
    let on_hub = library.is_some();
    // The hub names a sender `name.handle`; on the page it is the full address (S18).
    let host = library
        .as_ref()
        .map(|l| l.hub_url.address_host().to_owned());
    let full = |address: String| match &host {
        Some(host) if !address.contains('@') => format!("{address}@{host}"),
        _ => address,
    };
    let (on_request, requests, grants, blocks, audience_changing) =
        super::profiles::user(state, |_, conn| {
            Ok((
                library_keys::card_text(conn)?.on_request,
                access::waiting(conn, now())?
                    .into_iter()
                    .map(|r| {
                        let asked =
                            auto_letters::asked_more(conn, &r.account, &r.record_id)?.map(date);
                        Ok((r, asked))
                    })
                    .collect::<Result<Vec<_>, crate::storage::StorageError>>()?,
                access::grants(conn)?,
                access::blocks(conn)?,
                audience::change_pending(conn)?,
            ))
        })
        .await?;
    let (trusted, trusted_cap, automatic) = super::profiles::user(state, |_, conn| {
        Ok((
            access::trusted(conn)?,
            access::caps(conn)?.trusted,
            access::automatic(conn)?,
        ))
    })
    .await?;
    let is_trusted = |library: &AccountId| trusted.iter().any(|t| t.library == *library);
    // `name.handle@host` without the name: the library's own address.
    let library_of = |address: &str| {
        address
            .split_once('.')
            .map_or(address, |(_, library)| library)
            .to_owned()
    };
    let requests = requests
        .into_iter()
        .map(|(r, asked_more)| RequestView {
            why: match (r.decision, r.turned_away, r.trusted) {
                (None, true, _) => Some(
                    "It waits for you: their access was removed, or a request of theirs \
                     declined or blocked, before.",
                ),
                (None, false, true) => Some(
                    "Their library is trusted, but this request waits for you: it came before \
                     that, or the library has as many readers as it gets without you, or the \
                     hub had no room.",
                ),
                (None, false, false) if automatic && r.elsewhere => Some(
                    "The library gives its catalog to anyone on its own hub who asks; people \
                     of other hubs wait for you.",
                ),
                (None, false, false) if automatic => Some(
                    "The library gives its catalog to anyone who asks, but this request waits \
                     for you: it came before that, or as many people got in as may without \
                     you, or the hub had no room.",
                ),
                _ => None,
            },
            trust: (!r.trusted).then(|| library_of(&full(r.address.clone()))),
            asked_more,
            elsewhere: r.elsewhere,
            id: r.record_id,
            name: r.name,
            address: full(r.address),
            message: r.message,
            written: date(r.created_at),
            expires: date(r.expires_at),
            pending: r.decision.map(|d| match d {
                Decision::Allow => "Allowing: waiting for the next sync.",
                Decision::Decline => "Declining: waiting for the next sync.",
                Decision::Block => "Blocking: waiting for the next sync.",
            }),
            has_access: r.has_access,
        })
        .collect();
    let has_readers = grants.iter().any(|g| g.state == "granted");
    let grants: Vec<GrantView> = grants
        .into_iter()
        .map(|g| GrantView {
            account: g.account.to_string(),
            trust: (g.state == "granted" && !is_trusted(&g.library))
                .then(|| library_of(&full(g.address.clone()))),
            removable: g.state != "removing",
            catalog_only: g.state == "granted" && !g.books,
            origin: match g.origin {
                Origin::Manual => "allowed by an admin",
                Origin::Trusted => "from a trusted library",
                Origin::Automatic => "given automatically",
            },
            state: match (g.state.as_str(), g.granted_at) {
                ("granted", Some(at)) => format!("since {}", date(at)),
                ("removing", _) => "Removing: waiting for the next sync.".to_owned(),
                _ => "Allowing: waiting for the next sync.".to_owned(),
            },
            name: g.name,
            address: full(g.address),
        })
        .collect();
    let trusted = trusted
        .into_iter()
        .map(|t| TrustedView {
            library: t.library.to_string(),
            address: full(t.handle),
            since: date(t.since),
            books: t.level == Level::Books,
            grants: t.grants,
        })
        .collect();
    let blocks = blocks
        .into_iter()
        .map(|b| BlockView {
            account: b.account.to_string(),
            address: full(b.address),
            since: date(b.created_at),
            unblocking: b.state == "unblocking",
        })
        .collect();
    let (shared_now, tell_more) = super::profiles::user(state, |_, conn| {
        let template = auto_letters::template(conn, auto_letters::Event::TellMore)?;
        Ok((
            sharing::on_hub(conn, now())?,
            template.enabled && !template.text.trim().is_empty(),
        ))
    })
    .await?;
    let shared_now = shared_now
        .into_iter()
        .map(|(title, authors, until)| (title, authors, date(until)))
        .collect();
    let audience_changeable = !audience_changing && has_readers;
    let suggest_change = done == Some("removed") && audience_changeable;
    let urls = state.urls();
    let s = state.clone();
    let current_ = current.clone();
    let layout = state
        .db(move |conn| {
            Ok(Layout::new(
                &s,
                &current_,
                TITLE,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            )
            .in_section(Section::Dashboard))
        })
        .await?;
    let status = match refused {
        Some(_) => StatusCode::UNPROCESSABLE_ENTITY,
        None => StatusCode::OK,
    };
    let (typed, error) = match refused {
        Some((typed, why)) => (typed, Some(why)),
        None => (TypedTrust::default(), None),
    };
    let page = ReadersPage {
        layout,
        notice: done_text(done),
        error,
        typed,
        host: host.clone().unwrap_or_default(),
        on_hub,
        on_request,
        automatic,
        requests,
        grants,
        blocks,
        trusted,
        trusted_cap,
        action: urls.dashboard_readers(),
        hub_settings_action: urls.settings_hub(),
        letters_action: urls.dashboard_letters(),
        audience_changeable,
        audience_changing,
        suggest_change,
        shared_now,
        tell_more,
        auto_letters_action: urls.settings_auto_letters(),
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// The form of `POST /dashboard/readers`: `action` is `allow`, `decline` or `block`
/// (with `request`), `remove`, `unblock` or `allow-books` (with `account`). Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct ReadersForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    request: String,
    #[serde(default)]
    account: String,
    /// `trust-level`, `trust-end`: the trusted library.
    #[serde(default)]
    library: String,
    /// `trust-address`: the library's address.
    #[serde(default)]
    address: String,
    /// `trust`, `trust-address`, `trust-level`: `catalog` or `books`.
    #[serde(default)]
    level: String,
    /// `trust-level`, `trust-end`: also for the access given already.
    #[serde(default)]
    existing: Option<String>,
}

/// What the admin log says of a library trusted at `level`.
fn trust_detail(handle: &str, level: Level) -> String {
    match level {
        Level::Catalog => format!("{handle}: the catalog"),
        Level::Books => format!("{handle}: the catalog and books"),
    }
}

/// Finds the library at `address` for `library`, to trust it: the id it is kept by
/// ([`elsewhere::key`]) and its handle, `handle@hub` on another hub, or why not. The
/// address is read here, so a slip costs no call.
async fn find_library(
    state: &AppState,
    library: &HubLibrary,
    address: &str,
) -> Result<Result<(AccountId, String), String>, AppError> {
    use shelfgauge_core::address::{Address, Here, normalize_hub, parse};
    let host = normalize_hub(library.hub_url.address_host()).unwrap_or_default();
    let (handle, hub) = match parse(address, Here { hub: &host }) {
        Ok(Address::Library { handle, hub }) if hub != host => {
            (format!("{handle}@{hub}"), Some(hub))
        }
        Ok(Address::Library { handle, .. }) if handle == library.handle => {
            return Ok(Err("This is this library’s own address.".to_owned()));
        }
        Ok(Address::Library { handle, .. }) => (handle, None),
        Ok(_) => {
            return Ok(Err(format!(
                "This is not a library’s address: that has no name and dot before it, as \
                 smiths@{host}."
            )));
        }
        Err(_) => {
            return Ok(Err(format!(
                "This is not an address. A library’s looks like smiths@{host}."
            )));
        }
    };
    let (token, client) = (library.token.clone(), state.hub_client(&library.hub_url));
    let found = blocking(move || {
        let (id, handle, hub) = client.lookup_library(&token, &handle, hub.as_deref())?;
        Ok(match hub {
            Some(hub) => (elsewhere::key(Some(&hub), &id), format!("{handle}@{hub}")),
            None => (id, handle),
        })
    })
    .await?;
    Ok(
        found.map_err(|e: ClientError| match (e.code(), e.status()) {
            (Some("no_such_address"), _) => "There is no library at this address.".to_owned(),
            (Some("other_hub"), _) => {
                "This library’s hub does not pass requests on to other hubs, so nobody of that \
             library can ask here."
                    .to_owned()
            }
            (Some("hub_denied"), _) => {
                "The two hubs do not exchange requests: an operator does not allow it.".to_owned()
            }
            (Some("hub_key_changed"), _) => {
                "The other hub has a new key, and this library’s hub waits for its operator to \
             accept it."
                    .to_owned()
            }
            (Some("peer_refused"), _) => {
                "The other hub refuses: it does not exchange requests with this library’s hub, \
                 or not for that library."
                    .to_owned()
            }
            (_, Some(424)) => "The other hub does not answer now; try again later.".to_owned(),
            (Some("gone"), _) => "The library at this address was deleted.".to_owned(),
            (Some("rate_limited"), _) => {
                "The hub answers no more look-ups of this library for now; try again later."
                    .to_owned()
            }
            // A hub before 0.28 has no such call.
            (_, Some(404 | 405)) => {
                "The hub runs an older shelfgauge and cannot look a library up for this one. \
             Trust a library beside a request from its people instead, or ask the hub’s \
             operator to upgrade it."
                    .to_owned()
            }
            _ => e.user_text(),
        }),
    )
}

/// Also `trust` (with `request` or `account`, and `level`), `trust-address` (with
/// `address` and `level`), `trust-level` and `trust-end`
/// (with `library`).
///
/// `POST /dashboard/readers` (admin; also `tell-more` with `request`, V3 Phase 55): records a decision for the next round.
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<ReadersForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let done = match form.action.as_str() {
        name @ ("allow" | "decline" | "block") => {
            let decision = Decision::from_name(name).expect("one of the three");
            let request = form.request;
            let found = super::profiles::user(&state, move |state, conn| {
                let found = access::decide(conn, &request, decision)?;
                state.count_waiting(conn)?;
                Ok(found)
            })
            .await?;
            if !found {
                return Err(AppError::NotFound);
            }
            "decided"
        }
        "tell-more" => {
            let Some(library) = super::hub::hub_library(&state).await? else {
                return Err(AppError::NotFound);
            };
            let says = super::auto_letters::library_says(&state, library).await?;
            let request = form.request;
            let written = super::profiles::user(&state, move |_, conn| {
                Ok(auto_letters::ask_more(conn, &says, &request, now())?)
            })
            .await?;
            if !written {
                return Err(AppError::NotFound);
            }
            "asked-more"
        }
        "remove" | "unblock" => {
            let account: AccountId = form
                .account
                .parse()
                .map_err(|_| AppError::BadRequest("not an account".to_owned()))?;
            let remove = form.action == "remove";
            let found = super::profiles::user(&state, move |_, conn| {
                Ok(if remove {
                    access::remove_access(conn, &account)?
                } else {
                    access::unblock(conn, &account)?
                })
            })
            .await?;
            if !found {
                return Err(AppError::NotFound);
            }
            if remove { "removed" } else { "unblocked" }
        }
        "trust-address" => {
            let Some(library) = super::hub::hub_library(&state).await? else {
                return Err(AppError::NotFound);
            };
            let Some(level) = Level::from_name(&form.level) else {
                return Err(AppError::BadRequest("not a level".to_owned()));
            };
            match find_library(&state, &library, &form.address).await? {
                Err(why) => {
                    let typed = TypedTrust {
                        address: form.address,
                        books: level == Level::Books,
                    };
                    return show(&state, &current, &headers, None, Some((typed, why))).await;
                }
                Ok((id, handle)) => {
                    let by = current.id();
                    super::profiles::user(&state, move |_, conn| {
                        access::trust(conn, &id, &handle, level, now())?;
                        let detail = trust_detail(&handle, level);
                        let act = admin_log::Act::TrustOn;
                        Ok(admin_log::record(conn, Some(by), act, &detail, now())?)
                    })
                    .await?;
                }
            }
            "trusted"
        }
        "trust" | "trust-level" | "trust-end" => {
            if super::hub::hub_library(&state).await?.is_none() {
                return Err(AppError::NotFound);
            }
            let level = Level::from_name(&form.level);
            if level.is_none() && form.action != "trust-end" {
                return Err(AppError::BadRequest("not a level".to_owned()));
            }
            let level = level.unwrap_or(Level::Catalog);
            let id = |text: &str| {
                text.parse::<AccountId>()
                    .map_err(|_| AppError::BadRequest("not an id".to_owned()))
            };
            let existing = form.existing.is_some();
            let (by, request) = (current.id(), form.request.clone());
            enum Target {
                Request(String),
                Reader(AccountId),
                Library(AccountId),
            }
            let target = match form.action.as_str() {
                "trust" if !request.is_empty() => Target::Request(request),
                "trust" => Target::Reader(id(&form.account)?),
                _ => Target::Library(id(&form.library)?),
            };
            let end = form.action == "trust-end";
            let found = super::profiles::user(&state, move |state, conn| {
                let (handle, act) = match &target {
                    Target::Request(id) => (
                        access::trust_request(conn, id, level, now())?,
                        admin_log::Act::TrustOn,
                    ),
                    Target::Reader(id) => (
                        access::trust_reader(conn, id, level, now())?,
                        admin_log::Act::TrustOn,
                    ),
                    Target::Library(id) if end => (
                        access::end_trust(conn, id, existing)?,
                        admin_log::Act::TrustOff,
                    ),
                    Target::Library(id) => (
                        access::set_level(conn, id, level, existing)?,
                        admin_log::Act::TrustLevel,
                    ),
                };
                let Some(handle) = handle else {
                    return Ok(false);
                };
                let detail = match (end, level) {
                    (true, _) if existing => format!("{handle}: access removed"),
                    (true, _) => handle,
                    (false, level) => trust_detail(&handle, level),
                };
                admin_log::record(conn, Some(by), act, &detail, now())?;
                state.count_waiting(conn)?;
                Ok(true)
            })
            .await?;
            if !found {
                return Err(AppError::NotFound);
            }
            match (form.action.as_str(), existing) {
                ("trust", _) => "trusted",
                ("trust-level", _) => "level",
                (_, true) => "untrusted-removed",
                _ => "untrusted",
            }
        }
        "allow-books" => {
            let account: AccountId = form
                .account
                .parse()
                .map_err(|_| AppError::BadRequest("not an account".to_owned()))?;
            let by = current.id();
            let found = super::profiles::user(&state, move |_, conn| {
                let Some(address) = access::allow_books(conn, &account)? else {
                    return Ok(false);
                };
                let act = admin_log::Act::BooksAllowed;
                admin_log::record(conn, Some(by), act, &address, now())?;
                Ok(true)
            })
            .await?;
            if !found {
                return Err(AppError::NotFound);
            }
            "books"
        }
        "change-audience-key" => {
            super::profiles::user(&state, |_, conn| Ok(audience::request_change(conn)?)).await?;
            "audience"
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    tracing::info!(action = form.action.as_str(), "a reader decision noted");
    Ok(Redirect::to(&format!("{}?done={done}", state.urls().dashboard_readers())).into_response())
}
