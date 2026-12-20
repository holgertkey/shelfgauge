//! Settings → Automatic letters (V3 Phase 55): the templates of the letters the library
//! writes on events, each with its switch and **Restore default**, the messenger texts
//! that go with invite and reset links, and **Break** and **Closing** sent by a button to
//! everyone with access ([`crate::hub_client::auto_letters`]).

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::render;
use crate::annotations::now;
use crate::hub_client::auto_letters::{self, Event, TemplateError};
use crate::hub_client::store::HubLibrary;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

const TITLE: &str = "Automatic letters";

/// A template as the page shows it.
struct TemplateView {
    event: &'static str,
    title: &'static str,
    when: &'static str,
    enabled: bool,
    /// Whether it has a switch (a letter to everyone is sent by its button).
    switchable: bool,
    text: String,
    changed: bool,
    /// The placeholders with their braces.
    placeholders: String,
    /// **Break** or **Closing**: the form that sends it.
    broadcast: bool,
    /// The form asks for a date.
    dated: bool,
    /// What is wrong with the text just refused.
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "settings_auto_letters.html")]
struct AutoLettersPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    on_hub: bool,
    /// How many people have access.
    recipients: usize,
    today: String,
    templates: Vec<TemplateView>,
    action: String,
    letters_action: String,
    hub_settings_action: String,
    max_chars: usize,
}

/// The query of `GET /settings/auto-letters`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct AutoLettersDone {
    done: Option<String>,
    error: Option<String>,
    sent: Option<usize>,
}

fn done_text(query: &AutoLettersDone) -> Option<String> {
    Some(match query.done.as_deref()? {
        "saved" => "Saved.".to_owned(),
        "restored" => "The default text is back.".to_owned(),
        "sent" => match query.sent.unwrap_or(0) {
            0 => "No letter was written: everyone has it already, or the text is empty.".to_owned(),
            1 => "1 letter goes out with the library’s next sync.".to_owned(),
            n => format!("{n} letters go out with the library’s next sync."),
        },
        _ => return None,
    })
}

fn error_text(error: Option<&str>) -> Option<String> {
    Some(
        match error? {
            "confirm" => "Nothing was sent: tick the box to confirm.",
            "date" => "Nothing was sent: choose the day the library is back, today or later.",
            _ => return None,
        }
        .to_owned(),
    )
}

/// What the library's automatic letters say about it now.
pub(crate) async fn library_says(
    state: &AppState,
    library: HubLibrary,
) -> Result<auto_letters::Library, AppError> {
    let config = state.config().hub.clone();
    super::profiles::user(state, move |_, conn| {
        Ok(auto_letters::Library::of(conn, &library, &config, now())?)
    })
    .await
}

/// `GET /settings/auto-letters` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Query<AutoLettersDone>,
) -> Result<Response, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    show(&state, &current, mode, &query, None, StatusCode::OK).await
}

/// A template refused: the event, the switch and the text as sent, and why.
type Refused = (Event, bool, String, String);

async fn show(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    query: &AutoLettersDone,
    refused: Option<Refused>,
    status: StatusCode,
) -> Result<Response, AppError> {
    let on_hub = super::hub::hub_library(state).await?.is_some();
    let (recipients, templates) = super::profiles::user(state, |_, conn| {
        let templates = Event::ALL
            .into_iter()
            .map(|event| Ok((event, auto_letters::template(conn, event)?)))
            .collect::<Result<Vec<_>, crate::storage::StorageError>>()?;
        Ok((auto_letters::recipients(conn)?, templates))
    })
    .await?;
    let templates = templates
        .into_iter()
        .map(|(event, template)| {
            let refused = refused.as_ref().filter(|r| r.0 == event);
            TemplateView {
                event: event.as_str(),
                title: event.title(),
                when: event.when(),
                enabled: refused.map_or(template.enabled, |r| r.1),
                switchable: !event.is_broadcast(),
                text: refused.map_or(template.text, |r| r.2.clone()),
                changed: template.changed,
                placeholders: event
                    .placeholders()
                    .iter()
                    .map(|p| format!("{{{p}}}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                broadcast: event.is_broadcast(),
                dated: event == Event::Break,
                error: refused.map(|r| r.3.clone()),
            }
        })
        .collect();
    let urls = state.urls();
    let s = state.clone();
    let current = current.clone();
    let layout = state
        .db(move |conn| {
            Ok(Layout::new(
                &s,
                &current,
                TITLE,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            ))
        })
        .await?;
    let page = AutoLettersPage {
        layout,
        notice: done_text(query),
        error: error_text(query.error.as_deref()),
        on_hub,
        recipients,
        today: auto_letters::iso_day(now()),
        templates,
        action: urls.settings_auto_letters(),
        letters_action: urls.dashboard_letters(),
        hub_settings_action: urls.settings_hub(),
        max_chars: auto_letters::MAX_TEMPLATE_CHARS,
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// The form of `POST /settings/auto-letters`: `action` is `save` (with `text` and
/// `enabled`), `restore`, or `send` (Break with `until`, Closing; both with `confirm`),
/// each for `event`. Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct AutoLettersForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    until: String,
    #[serde(default)]
    confirm: Option<String>,
}

/// `POST /settings/auto-letters` (admin).
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<AutoLettersForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let event = Event::from_name(&form.event)
        .ok_or_else(|| AppError::BadRequest("unknown letter".to_owned()))?;
    let back = state.urls().settings_auto_letters();
    let to = |query: &str| {
        Ok(Redirect::to(&format!("{back}?{query}#letter-{}", event.as_str())).into_response())
    };
    let done = match form.action.as_str() {
        "save" => {
            let enabled = event.is_broadcast() || form.enabled.as_deref() == Some("on");
            let text = form.text.clone();
            let saved = super::profiles::user(&state, move |_, conn| {
                Ok(auto_letters::save(conn, event, enabled, &text))
            })
            .await?;
            match saved {
                Ok(()) => {}
                Err(TemplateError::Storage(e)) => return Err(e.into()),
                Err(e) => {
                    let mode = SidebarMode::from_headers(&headers);
                    let refused = Some((event, enabled, form.text, e.to_string()));
                    let query = AutoLettersDone::default();
                    let status = StatusCode::UNPROCESSABLE_ENTITY;
                    return show(&state, &current, mode, &query, refused, status).await;
                }
            }
            "done=saved".to_owned()
        }
        "restore" => {
            super::profiles::user(&state, move |_, conn| {
                Ok(auto_letters::restore_default(conn, event)?)
            })
            .await?;
            "done=restored".to_owned()
        }
        "send" if event.is_broadcast() => {
            let Some(library) = super::hub::hub_library(&state).await? else {
                return Err(AppError::NotFound);
            };
            if form.confirm.as_deref() != Some("on") {
                return to("error=confirm");
            }
            let until = (event == Event::Break).then(|| form.until.trim().to_owned());
            if let Some(day) = &until
                && (auto_letters::date_words(day).is_none() || *day < auto_letters::iso_day(now()))
            {
                return to("error=date");
            }
            let says = library_says(&state, library).await?;
            let sent = super::profiles::user(&state, move |_, conn| {
                Ok(auto_letters::broadcast(
                    conn,
                    &says,
                    event,
                    until.as_deref(),
                    now(),
                )?)
            })
            .await?;
            format!("done=sent&sent={sent}")
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    tracing::info!(
        action = form.action.as_str(),
        event = event.as_str(),
        "an automatic letter action noted"
    );
    to(&done)
}
