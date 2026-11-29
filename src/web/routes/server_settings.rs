//! Settings → Server and hub (Phase 30, decision 12): `[server]` and `[hub]` of
//! `config.toml`, editable on this computer only (other devices still cannot change
//! them: a remote change of `bind` or `auth` could lock the library out), applied by a
//! restart from inside; and the library's handle on its hub with **Change handle**.
//!
//! `hub.url` cannot change while the library is on its hub: the page points to
//! **Delete the library on this hub** first (moving between hubs is not in Phase 30).
//! The file is edited like the rest of the settings page ([`edit_restart_keys`]),
//! validated before it is written, and a form rendered before another edit of the
//! file is refused.

use std::net::IpAddr;

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{date, date_time, render};
use crate::config::edit::{edit_restart_keys, file_hash, read, write};
use crate::config::{AuthMode, Config};
use crate::hub::address::normalize_label;
use crate::hub_client::store;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

const TITLE: &str = "Server and hub";

#[derive(Template)]
#[template(path = "settings_server.html")]
struct ServerPage {
    layout: Layout,
    /// Whether the library holds its handle on the hub (Change handle is hidden).
    handle_held: bool,
    notice: Option<String>,
    error: Option<String>,
    rev: String,
    bind: String,
    /// Whether `bind` is one of the two choices (else it is shown as it is).
    bind_other: bool,
    port: u16,
    /// The command-line options that override the file (`--port 9000`), which the
    /// restart keeps.
    overridden: Vec<String>,
    allowed_hosts: String,
    auth_password: bool,
    remote_admin: bool,
    hub_url: String,
    /// The library is on its hub: `hub.url` is locked.
    hub_locked: bool,
    instance_name: String,
    sync_interval: u32,
    show_online: bool,
    /// `[hub] images`: `reduced`, `original` or `none`.
    images: &'static str,
    handle: Option<String>,
    /// How every member's address ends: `.handle@hub`.
    address_end: Option<String>,
    /// The library as its hub sees it, when it is on one.
    on_hub: Option<OnHubView>,
    action: String,
    restart_action: String,
    hub_action: String,
    settings_action: String,
}

/// The library on its hub as the page shows it: the operator's message, the
/// suspension, the quotas and what the operator did, with the reasons.
#[derive(Debug, Default)]
struct OnHubView {
    /// Why the hub could not tell.
    error: Option<String>,
    /// The operator's message to everyone, with its date.
    hub_notice: Option<(String, String)>,
    suspended: bool,
    /// `Stored: 12.0 MiB of 1.0 GiB`, `Books: 3 of 300`, `Accounts: 2 of 16`.
    usage: Vec<String>,
    /// Newest first.
    notices: Vec<OperatorNoticeView>,
    /// Probation and the deletion as unused, one sentence each (V3 Phase 44).
    standing: Vec<String>,
    /// Whether the library holds its handle (it can no longer change it).
    handle_held: bool,
    /// What the handle section says about holding it.
    handle_text: Option<String>,
    /// The hub deleted the library as unused: its hub data here was just cleared.
    removed: bool,
}

/// One action of the operator.
#[derive(Debug)]
struct OperatorNoticeView {
    when: String,
    text: String,
    reason: String,
}

/// A byte count as `12.0 MiB`.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `used of max` (`max` 0: no limit).
fn of(used: String, max: u64, max_text: impl Fn(u64) -> String) -> String {
    match max {
        0 => format!("{used} (no limit)"),
        max => format!("{used} of {}", max_text(max)),
    }
}

/// What an operator notice says, with the account's profile name when it is known.
fn notice_text(notice: &crate::hub_client::OperatorNotice, names: &[(String, String)]) -> String {
    let who = || {
        let name = (notice.account.as_deref())
            .and_then(|id| names.iter().find(|(account, _)| account == id))
            .map(|(_, name)| name.clone());
        match name {
            Some(name) => format!("The account of {name}"),
            None => "An account of the library".to_owned(),
        }
    };
    match notice.kind.as_str() {
        "suspended" => "The hub's operator suspended the library: it and its members can only \
                        read and export for now."
            .to_owned(),
        "resumed" => "The hub's operator lifted the library's suspension.".to_owned(),
        "takedown" => format!(
            "The hub's operator took a book down ({}); it cannot be sent to the hub again.",
            notice.detail.trim_start_matches("publication=")
        ),
        "quota" => format!(
            "The hub's operator changed the library's quotas ({}).",
            notice.detail
        ),
        "account_suspended" => format!("{} was suspended: it can only read and export.", who()),
        "account_resumed" => format!("{} is no longer suspended.", who()),
        "account_deleted" => format!("{} was deleted by the hub's operator.", who()),
        "probation_ended" => "The hub's operator ended the library's probation.".to_owned(),
        "probation_extended" => format!(
            "The hub's operator extended the library's probation{}.",
            (notice.detail.strip_prefix("until="))
                .and_then(|at| at.parse::<i64>().ok())
                .map(|at| format!(" until {}", date(at)))
                .unwrap_or_default()
        ),
        "established" => {
            "The library holds its handle now: it can no longer be changed.".to_owned()
        }
        "unestablished" => {
            "The hub's operator took the hold on the library's handle away: it can be \
             changed again, and is held again after another month online."
                .to_owned()
        }
        other => format!("The hub's operator: {other}."),
    }
}

/// The library as its hub sees it (one call each to `/api/info` and
/// `/api/library/state`).
async fn on_hub_view(state: &AppState, library: &store::HubLibrary) -> Result<OnHubView, AppError> {
    let (url, token) = (library.hub_url.clone(), library.token.clone());
    let fetched = super::hub::call(state, url, move |c| {
        Ok((c.info()?, c.library_state(&token)?))
    })
    .await?;
    let (info, hub_state) = match fetched {
        Ok(fetched) => fetched,
        Err(e) => {
            let removed = {
                let (state, library, e) = (state.clone(), library.clone(), e.clone());
                crate::web::blocking(move || {
                    crate::web::hub_sync::removed_as_unused(&state, &library, &e)
                })
                .await??
            };
            if removed {
                return Ok(OnHubView {
                    removed: true,
                    ..OnHubView::default()
                });
            }
            return Ok(OnHubView {
                error: Some(e.user_text()),
                ..OnHubView::default()
            });
        }
    };
    if library.unused_delete_at != hub_state.unused_delete_at {
        let at = hub_state.unused_delete_at;
        super::profiles::user(state, move |_, conn| {
            Ok(store::set_unused_delete_at(conn, at)?)
        })
        .await?;
    }
    let mut standing = Vec::new();
    if let Some(at) = hub_state.unused_delete_at {
        standing.push(format!(
            "Nobody has used the library on the hub yet: it will be deleted on {} unless \
             someone signs in on a device or a book is sent to a phone.",
            date(at)
        ));
    }
    if let Some(until) = hub_state.probation_until {
        standing.push(format!(
            "New on the hub: until {} it may store less and invite fewer people (shown \
             above).",
            date(until)
        ));
    }
    let handle_text = Some(if hub_state.handle_held {
        "Your handle is held: it can no longer be changed.".to_owned()
    } else {
        match hub_state.handle_held_earliest {
            Some(at) => format!(
                "You can still change your handle until it is held (after {} at the \
                 earliest: once the library is in use and was online for a month).",
                date(at)
            ),
            None => "You can still change your handle until it is held.".to_owned(),
        }
    });
    let names: Vec<(String, String)> = super::profiles::user(state, |_, conn| {
        let mut names = Vec::new();
        for account in store::accounts(conn)? {
            if let (Some(id), Some(profile)) = (
                account.account,
                crate::profiles::store::get(conn, account.profile)?,
            ) {
                names.push((id.to_string(), profile.name));
            }
        }
        Ok(names)
    })
    .await?;
    let usage = &hub_state.usage;
    let quotas = &hub_state.quotas;
    Ok(OnHubView {
        error: None,
        hub_notice: info.notice.map(|n| (n.text, date(n.at))),
        suspended: hub_state.suspended,
        usage: vec![
            format!("Stored: {}", of(size(usage.bytes), quotas.max_bytes, size)),
            format!(
                "Books: {}",
                of(
                    usage.publications.to_string(),
                    quotas.max_publications,
                    |n| n.to_string()
                )
            ),
            format!(
                "Accounts: {}",
                of(usage.accounts.to_string(), quotas.max_accounts, |n| n
                    .to_string())
            ),
        ],
        notices: (hub_state.notices.iter().rev())
            .map(|n| OperatorNoticeView {
                when: date_time(n.at),
                text: notice_text(n, &names),
                reason: n.reason.clone(),
            })
            .collect(),
        standing,
        handle_held: hub_state.handle_held,
        handle_text,
        removed: false,
    })
}

/// The query of `GET /settings/server`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ServerDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "saved" => "Saved in config.toml. Restart shelfgauge to apply the changes.",
            "unchanged" => "Nothing changed.",
            "handle" => {
                "The handle changed: every member's address ends in the new one now. Tell \
                 them; their devices stay signed in."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// Only on this computer.
fn local_only(current: &CurrentProfile) -> Result<(), AppError> {
    if current.remote {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

async fn layout(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
) -> Result<Layout, AppError> {
    let s = state.clone();
    let current = current.clone();
    state
        .db(move |conn| {
            Ok(Layout::new(
                &s,
                &current,
                TITLE,
                sidebar::build(conn, &s, mode, &Focus::None)?,
            ))
        })
        .await
}

/// The file's config (the running one when the file cannot be read or parsed) and
/// its hash.
fn file_config(state: &AppState) -> (Config, String, Option<String>) {
    match read(&state.library().config_path()) {
        Ok(text) => {
            let rev = file_hash(text.as_bytes());
            match Config::parse_unvalidated(&text) {
                Ok((config, _)) => (config, rev, None),
                Err(e) => (
                    (*state.config()).clone(),
                    rev,
                    Some(format!(
                        "config.toml is not valid TOML ({e}): fix it there first."
                    )),
                ),
            }
        }
        Err(e) => (
            (*state.config()).clone(),
            String::new(),
            Some(e.to_string()),
        ),
    }
}

/// Whether logins with passwords are on now or will be at the next start (config.toml):
/// then an admin must keep a password, or shelfgauge would not start.
pub(crate) fn password_login(state: &AppState) -> bool {
    state.auth().is_configured() || file_config(state).0.server.auth == AuthMode::Password
}

/// Why the last admin password stays (Settings → Profiles and My profile).
pub(crate) const LAST_ADMIN_PASSWORD: &str = "That would leave no admin with a password \
    while logins with passwords are on, and shelfgauge would not start. Give another admin \
    a password first, or turn logins with passwords off (Settings → Server and hub).";

async fn page_response(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    notice: Option<String>,
    error: Option<String>,
    status: StatusCode,
) -> Result<Response, AppError> {
    let (config, rev, file_error) = file_config(state);
    let mut library = super::hub::hub_library(state).await?;
    let mut on_hub = match &library {
        Some(library) => Some(on_hub_view(state, library).await?),
        None => None,
    };
    if on_hub.as_ref().is_some_and(|v| v.removed) {
        (library, on_hub) = (None, None);
    }
    let removed = super::hub::removed_text(state).await?;
    let bind = config.server.bind.to_string();
    let urls = state.urls();
    let page = ServerPage {
        layout: layout(state, current, mode).await?,
        handle_held: on_hub.as_ref().is_some_and(|v| v.handle_held),
        notice,
        error: error.or(removed).or(file_error),
        rev,
        bind_other: bind != "127.0.0.1" && bind != "0.0.0.0",
        bind,
        port: config.server.port,
        overridden: overridden(state),
        allowed_hosts: config.server.allowed_hosts.join("\n"),
        auth_password: config.server.auth == AuthMode::Password,
        remote_admin: config.server.remote_admin,
        hub_url: library
            .as_ref()
            .map_or(config.hub.url.clone(), |l| l.hub_url.to_string()),
        hub_locked: library.is_some(),
        instance_name: config.hub.instance_name.clone(),
        sync_interval: config.hub.sync_interval_minutes,
        show_online: config.hub.show_online,
        images: config.hub.images.as_str(),
        address_end: library
            .as_ref()
            .map(|l| format!(".{}@{}", l.handle, l.hub_url.address_host())),
        handle: library.map(|l| l.handle),
        on_hub,
        action: urls.settings_action("server"),
        restart_action: urls.settings_action("restart"),
        hub_action: urls.profile_hub(),
        settings_action: urls.settings(),
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// `GET /settings/server` (admin, this computer only).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Query<ServerDone>,
) -> Result<Response, AppError> {
    local_only(&current)?;
    let mode = SidebarMode::from_headers(&headers);
    page_response(
        &state,
        &current,
        mode,
        done_text(query.done.as_deref()),
        None,
        StatusCode::OK,
    )
    .await
}

/// The form of `POST /settings/server`. Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct ServerForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    rev: String,
    #[serde(default)]
    bind: String,
    #[serde(default)]
    port: String,
    #[serde(default)]
    allowed_hosts: String,
    #[serde(default)]
    auth: String,
    #[serde(default)]
    remote_admin: Option<String>,
    #[serde(default)]
    hub_url: String,
    #[serde(default)]
    instance_name: String,
    #[serde(default)]
    sync_interval: String,
    #[serde(default)]
    show_online: Option<String>,
    #[serde(default)]
    images: String,
    #[serde(default)]
    handle: String,
}

/// `POST /settings/server` (admin, this computer only): `save` writes `[server]` and
/// `[hub]` to `config.toml` (applied at the next start), `handle` changes the
/// library's handle on its hub.
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<ServerForm>, FormRejection>,
) -> Result<Response, AppError> {
    local_only(&current)?;
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let mode = SidebarMode::from_headers(&headers);
    let refused = |error: String| {
        let state = state.clone();
        let current = current.clone();
        async move {
            page_response(
                &state,
                &current,
                mode,
                None,
                Some(error),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
    };
    match form.action.as_str() {
        "save" => match save_config(&state, &form).await? {
            Ok(changed) => Ok(Redirect::to(&format!(
                "{}?done={}",
                state.urls().settings_action("server"),
                if changed { "saved" } else { "unchanged" }
            ))
            .into_response()),
            Err(error) => refused(error).await,
        },
        "handle" => {
            let Some(library) = super::hub::hub_library(&state).await? else {
                return refused("The library is not on a hub.".to_owned()).await;
            };
            let Some(handle) = normalize_label(&form.handle) else {
                return refused(super::hub::NAME_RULES.to_owned()).await;
            };
            let token = library.token.clone();
            let sent = handle.clone();
            match super::hub::call(&state, library.hub_url.clone(), move |c| {
                c.set_handle(&token, &sent)
            })
            .await?
            {
                Ok(()) => {
                    super::profiles::user(&state, move |_, conn| {
                        Ok(store::set_handle(conn, &handle)?)
                    })
                    .await?;
                    tracing::info!("library handle changed");
                    Ok(Redirect::to(&format!(
                        "{}?done=handle",
                        state.urls().settings_action("server")
                    ))
                    .into_response())
                }
                Err(e) => refused(e.user_text()).await,
            }
        }
        _ => Err(AppError::BadRequest("unknown action".to_owned())),
    }
}

/// The command-line options overriding `[server]`, as typed (`--port 9000`).
fn overridden(state: &AppState) -> Vec<String> {
    let o = state.overrides();
    let port = o.port.map(|p| format!("--port {p}"));
    let bind = o.bind.map(|b| format!("--bind {b}"));
    port.into_iter().chain(bind).collect()
}

/// Writes the form's `[server]` and `[hub]` values; `Ok(changed)` or a refusal.
async fn save_config(
    state: &AppState,
    form: &ServerForm,
) -> Result<Result<bool, String>, AppError> {
    let path = state.library().config_path();
    let text = read(&path).map_err(|e| AppError::Internal(e.to_string()))?;
    if file_hash(text.as_bytes()) != form.rev {
        return Ok(Err(
            "config.toml was changed since this page was shown: look at it again.".to_owned(),
        ));
    }
    let (mut new, _) = match Config::parse_unvalidated(&text) {
        Ok(parsed) => parsed,
        Err(e) => {
            return Ok(Err(
                format!("config.toml is not valid TOML ({e}).").to_owned()
            ));
        }
    };
    let Ok(bind) = form.bind.trim().parse::<IpAddr>() else {
        return Ok(Err(
            "The address to listen on is not an IP address.".to_owned()
        ));
    };
    let Ok(port) = form.port.trim().parse::<u16>() else {
        return Ok(Err("The port is a number from 1 to 65535.".to_owned()));
    };
    let Ok(sync) = form.sync_interval.trim().parse::<u32>() else {
        return Ok(Err("The sync interval is a number of minutes.".to_owned()));
    };
    new.server.bind = bind;
    new.server.port = port;
    new.server.allowed_hosts = form
        .allowed_hosts
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    new.server.auth = if form.auth == "password" {
        AuthMode::Password
    } else {
        AuthMode::None
    };
    new.server.remote_admin = form.remote_admin.is_some();
    if super::hub::hub_library(state).await?.is_none() {
        new.hub.url = form.hub_url.trim().to_owned();
    }
    new.hub.instance_name = form.instance_name.trim().to_owned();
    new.hub.sync_interval_minutes = sync;
    new.hub.show_online = form.show_online.is_some();
    new.hub.images = match form.images.as_str() {
        "original" => crate::config::ImageMode::Original,
        "none" => crate::config::ImageMode::None,
        _ => crate::config::ImageMode::Reduced,
    };
    // Normalized as the program reads them (the hub's address in its form), so the
    // file holds what is used and a save of the same values changes nothing.
    if let Err(e) = new.validate() {
        return Ok(Err(format!("`{}` {}", e.key, e.message)));
    }
    let edited = match edit_restart_keys(&text, &new) {
        Ok(edited) => edited,
        Err(e) => return Ok(Err(e.to_string())),
    };
    if edited == text {
        return Ok(Ok(false));
    }
    if let Err(e) = Config::from_toml(&edited, &path) {
        return Ok(Err(e
            .to_string()
            .replace(&path.display().to_string(), "config.toml")));
    }
    // A password login needs an admin with a password, or the next start fails.
    if new.server.auth == AuthMode::Password {
        let has = super::profiles::user(state, |_, conn| {
            Ok(crate::profiles::store::admin_has_password(conn)?)
        })
        .await?;
        if !has {
            return Ok(Err(
                "Logins with passwords need an admin with a password first (My profile → \
                 Password), or shelfgauge would not start."
                    .to_owned(),
            ));
        }
    }
    write(&path, &edited).map_err(|e| AppError::Internal(e.to_string()))?;
    tracing::info!("server and hub settings saved");
    Ok(Ok(true))
}

/// `POST /settings/restart` (admin, this computer only): restarts shelfgauge; the page
/// tells the browser to come back in a few seconds.
pub(crate) async fn restart(
    State(state): State<AppState>,
    current: CurrentProfile,
) -> Result<Response, AppError> {
    local_only(&current)?;
    tracing::info!("restart asked for on the settings page");
    let back = state.urls().settings_action("server");
    // After the answer is sent.
    let restarting = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        restarting.request_restart();
    });
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Restarting</title>\
         <p>shelfgauge is restarting. <a href=\"{back}\">Back to the settings</a> in a few \
         seconds (the address may have changed if you changed the port or the address it \
         listens on).</p>"
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        axum::response::Html(body),
    )
        .into_response())
}
