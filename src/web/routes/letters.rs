//! Dashboard → Letters (V3 Phases 53 and 56.3, S28): the library's mailbox, laid out as
//! Mail in the hub reader: the people who wrote to the library's address in the sidebar
//! (Waiting, All, Automatic, or a search), the open conversation beside it, and the
//! reply under it. There is no new letter from the library's address: it only replies,
//! while the hub's reply allowance lasts (`[mail] library_reply_days`). A reply is signed
//! with the library's name, and the admin's name after it if they choose; it is recorded
//! here and sent with the library's next sync ([`crate::hub_client::letters`]). The
//! writer's address is always shown next to the name they gave (S18); texts are shown as
//! text.
//!
//! Everything is rendered here and works without JavaScript. The page never waits for
//! the hub. The mailbox and its marks are shared by all admins; opening a conversation
//! marks its letters read.

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use shelfgauge_core::fold;

use super::{date, render};
use crate::annotations::now;
use crate::hub::AccountId;
use crate::hub_client::letters::{self, Conversation, ReplyError, Row};
use crate::hub_client::{access, library_keys};
use crate::web::hub_state;
use crate::web::layout::{Layout, Section, SidebarView};
use crate::web::profile::CurrentProfile;
use crate::web::{AppError, AppState, Urls};

const TITLE: &str = "Letters";

/// The longest start of a letter in the list, in characters.
const EXCERPT_CHARS: usize = 160;

/// The words kept before the one found, in a search result.
const WORDS_BEFORE: usize = 6;

/// Which conversations the list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    /// Those that wait for the admin's reply.
    Waiting,
    /// Everyone who wrote.
    All,
    /// The people who got automatic letters only.
    Automatic,
}

impl Show {
    fn parse(name: &str) -> Option<Self> {
        [Self::Waiting, Self::All, Self::Automatic]
            .into_iter()
            .find(|show| show.name() == name)
    }

    /// Its name in the address.
    fn name(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::All => "all",
            Self::Automatic => "automatic",
        }
    }

    fn takes(self, c: &Conversation) -> bool {
        match self {
            Self::Waiting => c.waiting,
            Self::All => wrote(c),
            Self::Automatic => !wrote(c),
        }
    }
}

/// Whether the person wrote to the library (else only automatic letters).
fn wrote(c: &Conversation) -> bool {
    c.letters.iter().any(|l| !l.out)
}

/// A filter of the list.
struct FilterView {
    title: &'static str,
    count: usize,
    href: String,
    current: bool,
}

/// A conversation in the list.
struct ItemView {
    name: String,
    address: String,
    /// The start of the last letter, or of the one found around the first word found.
    excerpt: String,
    /// Whether that letter is the library's.
    out: bool,
    date: String,
    unread: usize,
    href: String,
    current: bool,
}

/// A letter as the page shows it.
struct LetterView {
    id: i64,
    out: bool,
    name: String,
    text: String,
    /// The part of an earlier letter it quotes (empty: none).
    quote: String,
    /// Attachments in words ("A book: Title by Author").
    attachments: Vec<String>,
    /// The day, on the first letter of it.
    day: Option<String>,
    /// For an automatic letter: its event's title.
    event: Option<&'static str>,
    /// For a reply: "Sent on …", "Waiting for the next sync." or the refusal.
    state: Option<String>,
    unread: bool,
    /// The page with this letter quoted in the reply.
    quote_href: String,
}

/// The open conversation.
struct OpenView {
    account: String,
    name: String,
    address: String,
    /// Newest first, as in the hub reader.
    letters: Vec<LetterView>,
    may_reply: bool,
    waiting: bool,
    /// Marked as needing no reply.
    no_reply: bool,
    wrote: bool,
    /// The newest row shown: the marks reach no further.
    upto: i64,
    /// A request for the catalog waits.
    request: bool,
    /// The person has access to the catalog.
    has_access: bool,
    /// The letter quoted in the reply: its row and the quote.
    quoted: Option<(i64, String)>,
    /// The page without the quote.
    unquote_href: String,
}

#[derive(Template)]
#[template(path = "dashboard_letters.html")]
struct LettersPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    on_hub: bool,
    on_request: bool,
    filters: Vec<FilterView>,
    items: Vec<ItemView>,
    open: Option<OpenView>,
    /// The filter's name, kept through the forms.
    show: &'static str,
    /// The search (empty: none).
    query: String,
    /// The list without the search.
    list_href: String,
    action: String,
    auto_letters_action: String,
    hub_settings_action: String,
    readers_action: String,
    /// How the reply is signed: the library's name, and with the admin's.
    library_name: String,
    signed_by: String,
    /// A refused reply, to be changed: its text, and whether the admin's name goes too.
    draft: String,
    sign: bool,
    reply_days: u32,
    max_reply_chars: usize,
}

/// The query of `GET /dashboard/letters`: what is shown and what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct LettersQuery {
    /// The open conversation (an account).
    #[serde(default)]
    with: String,
    /// The filter ([`Show`]).
    #[serde(default)]
    show: String,
    /// The search in letters.
    #[serde(default)]
    q: String,
    /// The letter quoted in the reply.
    quote: Option<i64>,
    done: Option<String>,
}

/// A reply that was refused, shown again with its text.
struct Draft {
    text: String,
    sign: bool,
    error: String,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "replied" => "Noted: the reply goes out with the library's next sync.",
            "deleted" => "Deleted here; the other side keeps their copy.",
            "no-reply" => "Noted: no reply needed. The next letter of this person waits again.",
            "waiting" => "The conversation waits for a reply again.",
            _ => return None,
        }
        .to_owned(),
    )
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

/// `text` on one line from its word `from`, at most [`EXCERPT_CHARS`] characters.
fn excerpt(text: &str, from: usize) -> String {
    let mut out = String::new();
    if from > 0 {
        out.push('…');
    }
    let chars = text
        .split_whitespace()
        .skip(from)
        .flat_map(|word| word.chars().chain(std::iter::once(' ')));
    for (n, c) in chars.enumerate() {
        if n == EXCERPT_CHARS {
            out.truncate(out.trim_end().len());
            out.push('…');
            return out;
        }
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out
}

/// What the list says of letter `l`: its text, else what came with it.
fn letter_text(l: &Row) -> String {
    if l.text.trim().is_empty() {
        l.attachments
            .first()
            .map(attachment_text)
            .unwrap_or_default()
    } else {
        l.text.clone()
    }
}

/// The newest letter of `c` with every one of `words` (folded) in it, in its names or in
/// the person's address, and its excerpt around the first word found.
fn found<'c>(c: &'c Conversation, words: &[String]) -> Option<(&'c Row, String)> {
    let person = format!("{} {}", c.name, c.address);
    c.letters.iter().rev().find_map(|l| {
        let mut all = format!("{person} {} {} {}", l.name, l.quote, l.text);
        for a in &l.attachments {
            all.push(' ');
            all.push_str(&attachment_text(a));
        }
        let all = fold::fold_full(&all);
        if !words.iter().all(|w| all.contains(w.as_str())) {
            return None;
        }
        let text = letter_text(l);
        let at = text.split_whitespace().position(|word| {
            let word = fold::fold_full(word);
            words.iter().any(|w| word.contains(w.as_str()))
        });
        let from = at.unwrap_or(0).saturating_sub(WORDS_BEFORE);
        Some((l, excerpt(&text, from)))
    })
}

/// The addresses of the page with one filter and search.
struct Links<'a> {
    urls: &'a Urls,
    show: Show,
    query: &'a str,
}

impl Links<'_> {
    fn to(&self, account: &str, quote: Option<i64>) -> String {
        let quote = quote.map(|id| id.to_string()).unwrap_or_default();
        self.urls.dashboard_letters_at(&[
            ("show", self.show.name()),
            ("q", self.query),
            ("with", account),
            ("quote", &quote),
        ])
    }
}

/// The open conversation as the page shows it.
fn open_view(c: &Conversation, address: String, links: &Links<'_>, quote: Option<i64>) -> OpenView {
    let account = c.correspondent.to_string();
    let mut last_day = None;
    let letters = c
        .letters
        .iter()
        .rev()
        .map(|l| {
            let day = date(l.at);
            let first = last_day.as_ref() != Some(&day);
            last_day = Some(day.clone());
            LetterView {
                id: l.id,
                out: l.out,
                event: l.event.map(|e| e.title()),
                name: l.name.clone(),
                text: l.text.clone(),
                quote: l.quote.clone(),
                attachments: l.attachments.iter().map(attachment_text).collect(),
                day: first.then_some(day),
                state: l.out.then(|| match (l.sent_at, &l.error) {
                    (_, Some(code)) => format!("Not sent: {}.", letters::refusal_text(code)),
                    (Some(at), None) => format!("Sent on {}.", date(at)),
                    (None, None) => "Waiting for the next sync.".to_owned(),
                }),
                unread: l.unread,
                quote_href: links.to(&account, Some(l.id)),
            }
        })
        .collect();
    OpenView {
        name: c.name.clone(),
        address,
        letters,
        may_reply: c.may_reply,
        waiting: c.waiting,
        no_reply: c.no_reply && !c.waiting,
        wrote: wrote(c),
        upto: c.letters.iter().map(|l| l.id).max().unwrap_or_default(),
        request: false,
        has_access: false,
        quoted: c
            .letters
            .iter()
            .find(|l| Some(l.id) == quote)
            .map(|l| (l.id, letters::quote_start(&l.text))),
        unquote_href: links.to(&account, None),
        account,
    }
}

/// `GET /dashboard/letters` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    Query(query): Query<LettersQuery>,
) -> Result<Response, AppError> {
    show(&state, &current, query, None).await
}

/// The page for `query`, with the refused reply `draft`.
async fn show(
    state: &AppState,
    current: &CurrentProfile,
    query: LettersQuery,
    draft: Option<Draft>,
) -> Result<Response, AppError> {
    let library = super::hub::hub_library(state).await?;
    let host = library
        .as_ref()
        .map(|l| l.hub_url.address_host().to_owned());
    let full = |address: &str| match &host {
        Some(host) if !address.contains('@') => format!("{address}@{host}"),
        _ => address.to_owned(),
    };
    // As the number on the tab: what was last heard, never a wait for the hub.
    if let Some(library) = super::dashboard_hub::used_library(state).await? {
        hub_state::ask_if_old(state, &library);
    }
    let reply_days = library
        .as_ref()
        .map_or(letters::DEFAULT_REPLY_DAYS, |l| state.reply_days(l));
    let account = query.with.parse::<AccountId>().ok();
    let (card, all, request, has_access) = super::profiles::user(state, move |_, conn| {
        let all = letters::conversations(conn, reply_days, now())?;
        let (mut request, mut has_access) = (false, false);
        if let Some(open) = all.iter().find(|c| Some(c.correspondent) == account) {
            if let Some(last) = open.letters.iter().map(|l| l.id).max() {
                letters::mark_read(conn, &open.correspondent, last, now())?;
            }
            request = access::waiting(conn, now())?
                .iter()
                .any(|r| r.account == open.correspondent && r.decision.is_none());
            has_access = access::grants(conn)?
                .iter()
                .any(|g| g.account == open.correspondent && g.state == "granted");
        }
        Ok((library_keys::card_text(conn)?, all, request, has_access))
    })
    .await?;

    let shown = Show::parse(&query.show).unwrap_or_else(|| {
        if all.iter().any(|c| c.waiting) {
            Show::Waiting
        } else {
            Show::All
        }
    });
    let words = fold::words(&query.q);
    let search = if words.is_empty() {
        String::new()
    } else {
        query.q.trim().to_owned()
    };
    let urls = state.urls();
    let links = Links {
        urls,
        show: shown,
        query: &search,
    };
    let list = |show| Links {
        urls,
        show,
        query: "",
    };
    let mut items: Vec<ItemView> = Vec::new();
    for c in &all {
        let (l, excerpt, anchor) = if words.is_empty() {
            let Some(last) = c.letters.last().filter(|_| shown.takes(c)) else {
                continue;
            };
            (last, excerpt(&letter_text(last), 0), String::new())
        } else {
            let Some((l, excerpt)) = found(c, &words) else {
                continue;
            };
            (l, excerpt, format!("#letter-{}", l.id))
        };
        let current = Some(c.correspondent) == account;
        items.push(ItemView {
            name: c.name.clone(),
            address: full(&c.address),
            excerpt,
            out: l.out,
            date: date(l.at),
            // The open one has just been read.
            unread: if current {
                0
            } else {
                c.letters.iter().filter(|l| l.unread).count()
            },
            href: format!("{}{anchor}", links.to(&c.correspondent.to_string(), None)),
            current,
        });
    }
    let open = all
        .iter()
        .find(|c| Some(c.correspondent) == account)
        .map(|c| OpenView {
            request,
            has_access,
            ..open_view(c, full(&c.address), &links, query.quote)
        });
    let filters = [
        (Show::Waiting, "Waiting"),
        (Show::All, "All"),
        (Show::Automatic, "Automatic"),
    ]
    .map(|(show, title)| FilterView {
        title,
        count: all.iter().filter(|c| show.takes(c)).count(),
        href: list(show).to("", None),
        current: words.is_empty() && show == shown,
    })
    .into();
    let library_name = library_name(state, card.name);
    let signed_by = signature(&library_name, &current.profile.name, true);
    let (status, draft, sign, error) = match draft {
        Some(d) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            d.text,
            d.sign,
            Some(d.error),
        ),
        None => (StatusCode::OK, String::new(), false, None),
    };
    let page = LettersPage {
        // The list of conversations takes the place of the library's tree.
        layout: Layout::new(state, current, TITLE, SidebarView::default())
            .in_section(Section::Dashboard),
        notice: done_text(query.done.as_deref()),
        error,
        on_hub: library.is_some(),
        on_request: card.on_request,
        filters,
        items,
        open,
        show: shown.name(),
        list_href: list(shown).to("", None),
        query: search,
        action: urls.dashboard_letters(),
        auto_letters_action: urls.settings_auto_letters(),
        hub_settings_action: urls.settings_hub(),
        readers_action: urls.dashboard_readers(),
        library_name,
        signed_by,
        draft,
        sign,
        reply_days,
        max_reply_chars: letters::MAX_REPLY_CHARS,
    };
    Ok((
        status,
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

/// The form of `POST /dashboard/letters`: `action` is `reply` (with `account`, `text`,
/// `quote` for a letter to quote and `sign` when the admin's name goes with the
/// library's), `no-reply` (with `account` and `upto`, the newest letter shown),
/// `waiting` (takes that mark off), `delete` (with `letter`) or `delete-all` (with
/// `account`); `show` and `q` are the list to come back to. Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct LettersForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    letter: Option<i64>,
    #[serde(default)]
    upto: Option<i64>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    quote: Option<i64>,
    #[serde(default)]
    sign: Option<String>,
    #[serde(default)]
    show: String,
    #[serde(default)]
    q: String,
}

/// `POST /dashboard/letters` (admin).
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    form: Result<Form<LettersForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let account = || {
        form.account
            .parse::<AccountId>()
            .map_err(|_| AppError::BadRequest("not an account".to_owned()))
    };
    // The conversation stays open, except when it is gone.
    let mut with = form.account.as_str();
    let done = match form.action.as_str() {
        "reply" => {
            let account = account()?;
            let card =
                super::profiles::user(&state, |_, conn| Ok(library_keys::card_text(conn)?)).await?;
            let sign = form.sign.as_deref() == Some("on");
            let name = signature(
                &library_name(&state, card.name),
                &current.profile.name,
                sign,
            );
            let (text, quote) = (form.text.clone(), form.quote);
            let library = super::hub::hub_library(&state).await?;
            let max = library.and_then(|l| state.max_letter_bytes(&l));
            let result = super::profiles::user(&state, move |state, conn| {
                let result = letters::reply(conn, &account, &name, &text, quote, max, now());
                state.count_waiting(conn)?;
                Ok(result)
            })
            .await?;
            match result {
                Ok(_) => "replied",
                Err(ReplyError::Storage(e)) => return Err(e.into()),
                // Shown again with the text, so nothing written is lost.
                Err(e) => {
                    let query = LettersQuery {
                        with: form.account,
                        show: form.show,
                        q: form.q,
                        quote: form.quote,
                        done: None,
                    };
                    let draft = Draft {
                        error: e.to_string(),
                        text: form.text,
                        sign,
                    };
                    return show(&state, &current, query, Some(draft)).await;
                }
            }
        }
        action @ ("no-reply" | "waiting") => {
            let account = account()?;
            let (upto, done) = if action == "no-reply" {
                let upto = form
                    .upto
                    .ok_or_else(|| AppError::BadRequest("no letter".to_owned()))?;
                (Some(upto), "no-reply")
            } else {
                (None, "waiting")
            };
            super::profiles::user(&state, move |state, conn| {
                letters::set_no_reply(conn, &account, upto, now())?;
                state.count_waiting(conn)?;
                Ok(())
            })
            .await?;
            done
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
            with = "";
            "deleted"
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    tracing::info!(action = form.action.as_str(), "a letter action noted");
    let back = state.urls().dashboard_letters_at(&[
        ("show", &form.show),
        ("q", &form.q),
        ("with", with),
        ("done", done),
    ]);
    Ok(Redirect::to(&back).into_response())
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
    fn an_excerpt_is_one_line_and_bounded() {
        assert_eq!(excerpt("  One\n\ntwo ", 0), "One two");
        assert_eq!(excerpt("One two three", 2), "…three");
        let long = excerpt(&"ж".repeat(500), 0);
        assert_eq!(long.chars().count(), EXCERPT_CHARS + 1);
        assert!(long.ends_with('…'));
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
