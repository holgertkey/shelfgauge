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
use crate::hub_client::access::{self, Decision, Origin};
use crate::hub_client::audience;
use crate::hub_client::auto_letters;
use crate::hub_client::library_keys;
use crate::hub_client::sharing;
use crate::profiles::admin_log;
use crate::web::layout::{Layout, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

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
    /// The library is on a hub.
    on_hub: bool,
    on_request: bool,
    requests: Vec<RequestView>,
    grants: Vec<GrantView>,
    blocks: Vec<BlockView>,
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
    let mode = SidebarMode::from_headers(&headers);
    let library = super::hub::hub_library(&state).await?;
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
        super::profiles::user(&state, |_, conn| {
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
    let requests = requests
        .into_iter()
        .map(|(r, asked_more)| RequestView {
            asked_more,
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
    let grants: Vec<GrantView> = grants
        .into_iter()
        .map(|g| GrantView {
            account: g.account.to_string(),
            removable: g.state == "granted",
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
    let blocks = blocks
        .into_iter()
        .map(|b| BlockView {
            account: b.account.to_string(),
            address: full(b.address),
            since: date(b.created_at),
            unblocking: b.state == "unblocking",
        })
        .collect();
    let (shared_now, tell_more) = super::profiles::user(&state, |_, conn| {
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
    let audience_changeable = !audience_changing && grants.iter().any(|g| g.removable);
    let suggest_change = query.done.as_deref() == Some("removed") && audience_changeable;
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
    let page = ReadersPage {
        layout,
        notice: done_text(query.done.as_deref()),
        on_hub,
        on_request,
        requests,
        grants,
        blocks,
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
        StatusCode::OK,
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
}

/// `POST /dashboard/readers` (admin; also `tell-more` with `request`, V3 Phase 55): records a decision for the next round.
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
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
