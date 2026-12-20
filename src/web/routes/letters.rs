//! Dashboard → Letters (V3 Phase 53, S28): letters people of the hub wrote to the
//! library's address, by person, with **Reply** and **Delete**. There is no new letter
//! from the library's address: it only replies, while the hub's reply allowance lasts
//! (`[mail] library_reply_days`). A reply is signed with the library's name, and the
//! admin's name after it if they choose; it is recorded here and sent with the
//! library's next sync ([`crate::hub_client::letters`]). The writer's address is always
//! shown next to the name they gave (S18); texts are shown as text.

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{date, render};
use crate::annotations::now;
use crate::hub::AccountId;
use crate::hub_client::letters::{self, ReplyError};
use crate::hub_client::library_keys;
use crate::web::layout::{Layout, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

const TITLE: &str = "Letters";

/// A letter as the page shows it.
struct LetterView {
    id: i64,
    out: bool,
    name: String,
    text: String,
    /// The part of an earlier letter a letter in quotes (empty: none).
    quote: String,
    /// Attachments in words ("A book: Title by Author").
    attachments: Vec<String>,
    written: String,
    /// For an automatic letter: its event's title.
    event: Option<&'static str>,
    /// For a reply: "Sent on …", "Waiting for the next sync." or the refusal.
    state: Option<String>,
}

/// A conversation.
struct ConversationView {
    account: String,
    name: String,
    address: String,
    letters: Vec<LetterView>,
    may_reply: bool,
    /// Whether the person wrote to the library (else only automatic letters).
    wrote: bool,
}

#[derive(Template)]
#[template(path = "dashboard_letters.html")]
struct LettersPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    on_hub: bool,
    on_request: bool,
    /// The conversations with people who wrote.
    conversations: Vec<ConversationView>,
    /// The people who got automatic letters only.
    automatic: Vec<ConversationView>,
    action: String,
    auto_letters_action: String,
    hub_settings_action: String,
    readers_action: String,
    /// How the reply is signed: the library's name, and with the admin's.
    library_name: String,
    signed_by: String,
    reply_days: u32,
    max_reply_chars: usize,
}

/// The query of `GET /dashboard/letters`: what was just done, or what went wrong.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct LettersDone {
    done: Option<String>,
    error: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "replied" => "Noted: the reply goes out with the library's next sync.",
            "deleted" => "Deleted here; the other side keeps their copy.",
            _ => return None,
        }
        .to_owned(),
    )
}

fn error_text(error: Option<&str>) -> Option<String> {
    Some(match error? {
        "empty" => "Write something first.".to_owned(),
        "long" => format!(
            "A reply has at most {} characters.",
            letters::MAX_REPLY_CHARS
        ),
        "none" => "The library replies only to a letter it got.".to_owned(),
        _ => return None,
    })
}

/// An attachment in words.
fn attachment_text(value: &serde_json::Value) -> String {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    // The book's title and authors: on the attachment, or in its `book` object.
    let book = value.get("book").filter(|b| b.is_object()).unwrap_or(value);
    let title = book
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let authors = match book.get("authors") {
        Some(serde_json::Value::Array(list)) => list
            .iter()
            .filter_map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Some(v) => v.as_str().unwrap_or_default().to_owned(),
        None => String::new(),
    };
    let text = |key: &str| match key {
        "title" => title.to_owned(),
        "authors" => authors.clone(),
        _ => text(key).to_owned(),
    };
    match text("type").as_str() {
        "book" => {
            let (title, authors) = (text("title"), text("authors"));
            if authors.is_empty() {
                format!("A book: {title}")
            } else {
                format!("A book: {title} by {authors}")
            }
        }
        "quote" if text("title").is_empty() => format!("A quote: “{}”", text("text")),
        "quote" => format!("A quote from {}: “{}”", text("title"), text("text")),
        "place" if text("title").is_empty() => "A place in a book".to_owned(),
        "place" => format!("A place in {}", text("title")),
        _ => "Something this version cannot show".to_owned(),
    }
}

/// The library's name as a reply is signed.
fn library_name(state: &AppState, card_name: String) -> String {
    let name = if card_name.trim().is_empty() {
        super::hub::device_name(state)
    } else {
        card_name
    };
    name.trim().to_owned()
}

/// `GET /dashboard/letters` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Query<LettersDone>,
) -> Result<Response, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    let library = super::hub::hub_library(&state).await?;
    let on_hub = library.is_some();
    let host = library
        .as_ref()
        .map(|l| l.hub_url.address_host().to_owned());
    let full = |address: String| match &host {
        Some(host) if !address.contains('@') => format!("{address}@{host}"),
        _ => address,
    };
    let reply_days = match &library {
        Some(library) => super::hub::call(&state, library.hub_url.clone(), |c| c.info())
            .await?
            .ok()
            .and_then(|info| info.mail)
            .map_or(letters::DEFAULT_REPLY_DAYS, |m| m.library_reply_days),
        None => letters::DEFAULT_REPLY_DAYS,
    };
    let (card, conversations) = super::profiles::user(&state, move |_, conn| {
        Ok((
            library_keys::card_text(conn)?,
            letters::conversations(conn, reply_days, now())?,
        ))
    })
    .await?;
    let library_name = library_name(&state, card.name);
    let (conversations, automatic) = conversations
        .into_iter()
        .map(|c| ConversationView {
            wrote: c.letters.iter().any(|l| !l.out),
            account: c.correspondent.to_string(),
            name: c.name,
            address: full(c.address),
            may_reply: c.may_reply,
            letters: c
                .letters
                .into_iter()
                .map(|l| LetterView {
                    id: l.id,
                    out: l.out,
                    event: l.event.map(|e| e.title()),
                    name: l.name,
                    text: l.text,
                    quote: l.quote,
                    attachments: l.attachments.iter().map(attachment_text).collect(),
                    written: date(l.at),
                    state: l.out.then(|| match (l.sent_at, &l.error) {
                        (_, Some(code)) => format!("Not sent: {}.", letters::refusal_text(code)),
                        (Some(at), None) => format!("Sent on {}.", date(at)),
                        (None, None) => "Waiting for the next sync.".to_owned(),
                    }),
                })
                .collect(),
        })
        .partition(|c: &ConversationView| c.wrote);
    let urls = state.urls();
    let s = state.clone();
    let current_ = current.clone();
    let signed_by = signature(&library_name, &current.profile.name, true);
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
    let page = LettersPage {
        layout,
        notice: done_text(query.done.as_deref()),
        error: error_text(query.error.as_deref()),
        on_hub,
        on_request: card.on_request,
        conversations,
        automatic,
        action: urls.dashboard_letters(),
        auto_letters_action: urls.settings_auto_letters(),
        hub_settings_action: urls.settings_hub(),
        readers_action: urls.dashboard_readers(),
        library_name,
        signed_by,
        reply_days,
        max_reply_chars: letters::MAX_REPLY_CHARS,
    };
    Ok((
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// How a reply is signed: the library's name, with the admin's after it when `with`.
pub(crate) fn signature(library: &str, admin: &str, with: bool) -> String {
    let admin = admin.trim();
    let name = if with && !admin.is_empty() {
        format!("{library} — {admin}")
    } else {
        library.to_owned()
    };
    name.chars()
        .take(shelfgauge_core::mail::MAX_NAME_CHARS)
        .collect()
}

/// The form of `POST /dashboard/letters`: `action` is `reply` (with `account`, `text`
/// and `sign` when the admin's name goes with the library's), `delete` (with `letter`)
/// or `delete-all` (with `account`). Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct LettersForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    letter: Option<i64>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    sign: Option<String>,
}

/// `POST /dashboard/letters` (admin).
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    form: Result<Form<LettersForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let back = state.urls().dashboard_letters();
    let account = || {
        form.account
            .parse::<AccountId>()
            .map_err(|_| AppError::BadRequest("not an account".to_owned()))
    };
    let done = match form.action.as_str() {
        "reply" => {
            let account = account()?;
            let card =
                super::profiles::user(&state, |_, conn| Ok(library_keys::card_text(conn)?)).await?;
            let name = signature(
                &library_name(&state, card.name),
                &current.profile.name,
                form.sign.as_deref() == Some("on"),
            );
            let text = form.text.clone();
            let result = super::profiles::user(&state, move |state, conn| {
                let result = letters::reply(conn, &account, &name, &text, now());
                state.count_waiting(conn)?;
                Ok(result)
            })
            .await?;
            match result {
                Ok(_) => "replied",
                Err(ReplyError::Storage(e)) => return Err(e.into()),
                Err(e) => {
                    let code = match e {
                        ReplyError::Empty => "empty",
                        ReplyError::TooLong => "long",
                        _ => "none",
                    };
                    return Ok(Redirect::to(&format!(
                        "{back}?error={code}#letters-{}",
                        form.account
                    ))
                    .into_response());
                }
            }
        }
        "delete" => {
            let id = form
                .letter
                .ok_or_else(|| AppError::BadRequest("no letter".to_owned()))?;
            let found = super::profiles::user(&state, move |state, conn| {
                let found = letters::delete(conn, id)?;
                state.count_waiting(conn)?;
                Ok(found)
            })
            .await?;
            if !found {
                return Err(AppError::NotFound);
            }
            "deleted"
        }
        "delete-all" => {
            let account = account()?;
            super::profiles::user(&state, move |state, conn| {
                letters::delete_conversation(conn, &account)?;
                state.count_waiting(conn)?;
                Ok(())
            })
            .await?;
            "deleted"
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    tracing::info!(action = form.action.as_str(), "a letter action noted");
    Ok(Redirect::to(&format!("{back}?done={done}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_signed_with_the_library_and_maybe_the_admin() {
        assert_eq!(signature("Smiths", "Holger", false), "Smiths");
        assert_eq!(signature("Smiths", "Holger", true), "Smiths — Holger");
        assert_eq!(signature("Smiths", "  ", true), "Smiths");
        let long = "x".repeat(100);
        assert_eq!(
            signature(&long, "Holger", true).chars().count(),
            shelfgauge_core::mail::MAX_NAME_CHARS
        );
    }

    #[test]
    fn attachments_are_told_in_words() {
        let book = serde_json::json!({"type": "book", "title": "Emma", "authors": "Austen"});
        assert_eq!(attachment_text(&book), "A book: Emma by Austen");
        let quote = serde_json::json!({"type": "quote", "text": "Call me Ishmael.",
            "book": {"title": "Moby-Dick", "authors": ["Herman Melville"]}});
        assert_eq!(
            attachment_text(&quote),
            "A quote from Moby-Dick: “Call me Ishmael.”"
        );
        let unknown = serde_json::json!({"type": "map"});
        assert_eq!(
            attachment_text(&unknown),
            "Something this version cannot show"
        );
    }
}
