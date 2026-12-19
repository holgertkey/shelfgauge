//! Settings → Readers from other libraries (V3 Phase 50): the requests for the
//! library's catalog with **Allow**, **Decline** and **Block**, the people with access
//! and **Remove access**, the blocked accounts and **Unblock**. A click only records
//! the decision; the library's next round carries it out on the hub
//! ([`crate::hub_client::access`]). The requester's address is always shown next to
//! the name they gave (S18); their message is shown as text.
//!
//! **Change audience key** (V3 Phase 51, [`crate::hub_client::audience`]) is offered
//! with the people with access, and suggested after **Remove access**; it too is
//! carried out in the next round.
//!
//! **Share books with people who have access** (V3 Phase 52,
//! [`crate::hub_client::sharing`]): off by default, offered only while the hub shares
//! books between libraries (its `/api/info`), with the books per person and day and
//! the days a copy stays, each within the hub's most; the copies on the hub now are
//! listed.

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{date, render};
use crate::annotations::now;
use crate::hub::AccountId;
use crate::hub_client::access::{self, Decision};
use crate::hub_client::audience;
use crate::hub_client::auto_letters;
use crate::hub_client::library_keys;
use crate::hub_client::sharing;
use crate::web::layout::{Layout, SidebarMode};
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
    /// Remove access is offered.
    removable: bool,
}

/// A blocked account.
struct BlockView {
    account: String,
    address: String,
    since: String,
    unblocking: bool,
}

#[derive(Template)]
#[template(path = "settings_readers.html")]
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
    /// Whether the hub shares books between libraries (`None`: not reached).
    hub_shares: Option<bool>,
    /// The sharing switch.
    sharing_on: bool,
    /// Books per person and day, and the hub's most.
    books_per_day: u32,
    max_books_per_day: u32,
    /// Days a copy stays, and the hub's most.
    copy_days: u32,
    max_copy_days: u32,
    /// The copies on the hub now: title, authors, until.
    shared_now: Vec<(String, String, String)>,
    /// Whether **Tell us more** is on.
    tell_more: bool,
    auto_letters_action: String,
}

/// The query of `GET /settings/readers`: what was just done.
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
            "audience" => {
                "Noted: the new audience key goes to everyone with access with the library's \
                 next sync; their catalog of this library is then sealed again under it."
            }
            "unblocked" => "Noted: the hub takes their requests again after the next sync.",
            "sharing" => "Saved.",
            "asked-more" => {
                "Noted: the letter goes out with the library's next sync. The request keeps \
                 waiting; the answer comes to Letters."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// `GET /settings/readers` (admin).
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
    let lending = match &library {
        Some(library) => super::hub::call(&state, library.hub_url.clone(), |c| c.info())
            .await?
            .ok()
            .map(|info| info.lending),
        None => None,
    };
    let hub_shares = lending
        .as_ref()
        .map(|l| l.as_ref().is_some_and(|l| l.outsiders));
    let lending = lending.flatten();
    let (settings, shared_now, tell_more) = super::profiles::user(&state, |_, conn| {
        let template = auto_letters::template(conn, auto_letters::Event::TellMore)?;
        Ok((
            sharing::settings(conn)?,
            sharing::on_hub(conn, now())?,
            template.enabled && !template.text.trim().is_empty(),
        ))
    })
    .await?;
    let max_books_per_day = lending
        .as_ref()
        .and_then(|l| l.book_requests_per_day)
        .unwrap_or(3);
    let max_copy_days = lending
        .as_ref()
        .and_then(|l| l.max_lent_copy_days)
        .unwrap_or(3);
    let effective = sharing::Effective::of(
        &settings,
        Some(&crate::hub_client::HubLending {
            access_request_days: 0,
            max_record_bytes: 0,
            outsiders: true,
            book_requests_per_day: Some(max_books_per_day),
            max_lent_copy_days: Some(max_copy_days),
        }),
    );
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
            ))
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
        action: urls.settings_readers(),
        hub_settings_action: urls.settings_hub(),
        letters_action: urls.settings_letters(),
        audience_changeable,
        audience_changing,
        suggest_change,
        hub_shares,
        sharing_on: settings.enabled,
        books_per_day: effective.books_per_day,
        max_books_per_day,
        copy_days: effective.copy_days,
        max_copy_days,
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

/// The form of `POST /settings/readers`: `action` is `allow`, `decline` or `block`
/// (with `request`), `remove` or `unblock` (with `account`). Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct ReadersForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    request: String,
    #[serde(default)]
    account: String,
    /// `sharing`: the switch (`on` when checked).
    #[serde(default)]
    enabled: Option<String>,
    /// `sharing`: books per person and day.
    #[serde(default)]
    books_per_day: Option<u32>,
    /// `sharing`: days a copy stays.
    #[serde(default)]
    copy_days: Option<u32>,
}

/// `POST /settings/readers` (admin; also `tell-more` with `request`, V3 Phase 55): records a decision for the next round.
pub(crate) async fn save(
    State(state): State<AppState>,
    form: Result<Form<ReadersForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let done = match form.action.as_str() {
        name @ ("allow" | "decline" | "block") => {
            let decision = Decision::from_name(name).expect("one of the three");
            let request = form.request;
            let found = super::profiles::user(&state, move |_, conn| {
                Ok(access::decide(conn, &request, decision)?)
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
        "sharing" => {
            let settings = sharing::Settings {
                enabled: form.enabled.as_deref() == Some("on"),
                books_per_day: form.books_per_day.filter(|n| (1..=100).contains(n)),
                copy_days: form.copy_days.filter(|n| (1..=30).contains(n)),
            };
            super::profiles::user(&state, move |_, conn| {
                Ok(sharing::set_settings(conn, &settings)?)
            })
            .await?;
            "sharing"
        }
        "change-audience-key" => {
            super::profiles::user(&state, |_, conn| Ok(audience::request_change(conn)?)).await?;
            "audience"
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    tracing::info!(action = form.action.as_str(), "a reader decision noted");
    Ok(Redirect::to(&format!("{}?done={done}", state.urls().settings_readers())).into_response())
}
