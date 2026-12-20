//! Settings → Server (Phase 30, decision 12; V3 Phase 44.1): `[server]` of
//! `config.toml`, editable on this computer only (other devices still cannot change
//! them: a remote change of `bind` or `auth` could lock the library out), applied by
//! **Save and restart** (decision 4: said before the button), **Restart** with what
//! runs now, and **Make
//! a copy of the library** (V3 Phase 53.4, [`crate::copy`]). The `[hub]` keys are on
//! Settings → Hub ([`super::hub_settings`]).
//!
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

use super::render;
use crate::config::edit::{edit_restart_keys, file_hash, read, write};
use crate::config::{AuthMode, Config, ServerConfig};
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

const TITLE: &str = "Server";

/// A value of `[server]` as shelfgauge runs with it.
struct RunningRow {
    label: &'static str,
    value: String,
    /// What overrides it, or what the file says now.
    note: String,
}

#[derive(Template)]
#[template(path = "settings_server.html")]
struct ServerPage {
    layout: Layout,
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
    action: String,
    restart_action: String,
    copy_action: String,
    /// Where a copy goes.
    copy_to: String,
    settings_action: String,
    hub_settings_action: String,
    /// What shelfgauge runs with now.
    running: Vec<RunningRow>,
}

/// The query of `GET /settings/server`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ServerDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "unchanged" => "Nothing changed.",
            _ => return None,
        }
        .to_owned(),
    )
}

/// Only on this computer.
pub(super) fn local_only(current: &CurrentProfile) -> Result<(), AppError> {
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
pub(super) fn file_config(state: &AppState) -> (Config, String, Option<String>) {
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
    a password first, or turn logins with passwords off (Settings → Server).";

/// The `[server]` values shelfgauge runs with, with what overrides them or differs in
/// the file (`file`: its valid values).
fn running_rows(state: &AppState, file: Option<&ServerConfig>) -> Vec<RunningRow> {
    let running = state.server();
    let overrides = state.overrides();
    let restart = |file_value: Option<String>, running_value: &str| match file_value {
        Some(v) if v != running_value => {
            format!("config.toml now says {v}; restart shelfgauge to apply it")
        }
        _ => String::new(),
    };
    let bind = running.bind.to_string();
    let port = running.port.to_string();
    let hosts = if running.allowed_hosts.is_empty() {
        "none".to_owned()
    } else {
        running.allowed_hosts.join(", ")
    };
    let file_hosts = file.map(|f| {
        if f.allowed_hosts.is_empty() {
            "none".to_owned()
        } else {
            f.allowed_hosts.join(", ")
        }
    });
    vec![
        RunningRow {
            label: "Address",
            note: match overrides.bind {
                Some(_) => format!(
                    "--bind overrides {} from config.toml",
                    file.map_or_else(|| "the value".to_owned(), |f| f.bind.to_string())
                ),
                None => restart(file.map(|f| f.bind.to_string()), &bind),
            },
            value: bind,
        },
        RunningRow {
            label: "Port",
            note: match overrides.port {
                Some(_) => format!(
                    "--port overrides {} from config.toml",
                    file.map_or_else(|| "the value".to_owned(), |f| f.port.to_string())
                ),
                None => restart(file.map(|f| f.port.to_string()), &port),
            },
            value: port,
        },
        RunningRow {
            label: "Allowed hosts",
            note: restart(file_hosts, &hosts),
            value: hosts,
        },
        RunningRow {
            label: "URL prefix",
            note: restart(file.map(|f| f.base_path.clone()), &running.base_path),
            value: running.base_path.clone(),
        },
        RunningRow {
            label: "Login from other devices",
            note: restart(
                file.map(|f| f.auth.as_str().to_owned()),
                running.auth.as_str(),
            ),
            value: running.auth.as_str().to_owned(),
        },
        RunningRow {
            label: "Admin pages from other devices",
            note: restart(
                file.map(|f| yes_no(f.remote_admin)),
                &yes_no(running.remote_admin),
            ),
            value: yes_no(running.remote_admin),
        },
    ]
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}

async fn page_response(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    notice: Option<String>,
    error: Option<String>,
    status: StatusCode,
) -> Result<Response, AppError> {
    let (config, rev, file_error) = file_config(state);
    let mut valid = config.clone();
    let file = (file_error.is_none() && valid.validate().is_ok()).then_some(&valid.server);
    let running = running_rows(state, file);
    let bind = config.server.bind.to_string();
    let urls = state.urls();
    let page = ServerPage {
        layout: layout(state, current, mode).await?,
        notice,
        error: error.or(file_error),
        rev,
        bind_other: bind != "127.0.0.1" && bind != "0.0.0.0",
        bind,
        port: config.server.port,
        overridden: overridden(state),
        allowed_hosts: config.server.allowed_hosts.join("\n"),
        auth_password: config.server.auth == AuthMode::Password,
        remote_admin: config.server.remote_admin,
        action: urls.settings_action("server"),
        restart_action: urls.settings_action("restart"),
        copy_action: urls.settings_action("copy"),
        copy_to: crate::copy::default_destination(state.library(), crate::annotations::now())
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        settings_action: urls.settings(),
        hub_settings_action: urls.settings_hub(),
        running,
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
}

/// `POST /settings/server` (admin, this computer only): `save` writes `[server]` to
/// `config.toml` and restarts shelfgauge to apply it (nothing changed: no restart).
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<ServerForm>, FormRejection>,
) -> Result<Response, AppError> {
    local_only(&current)?;
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let mode = SidebarMode::from_headers(&headers);
    match form.action.as_str() {
        "save" => match save_config(&state, &form).await? {
            Ok(true) => Ok(restarting(&state)),
            Ok(false) => Ok(Redirect::to(&format!(
                "{}?done=unchanged",
                state.urls().settings_action("server")
            ))
            .into_response()),
            Err(error) => {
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
        },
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

/// Writes the form's `[server]` values; `Ok(changed)` or a refusal.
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
    // Normalized as the program reads them, so the file holds what is used and a save
    // of the same values changes nothing.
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
    tracing::info!("server settings saved");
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
    Ok(restarting(&state))
}

/// `POST /settings/copy` (admin, this computer only): makes a copy of the library
/// beside its folder ([`crate::copy`]) and shows where it went.
pub(crate) async fn copy(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    local_only(&current)?;
    let mode = SidebarMode::from_headers(&headers);
    let library = state.library().clone();
    let made = crate::web::blocking(move || {
        let to = crate::copy::default_destination(&library, crate::annotations::now());
        crate::copy::make(&library, &to)
    })
    .await?;
    let (notice, error, status) = match made {
        Ok(report) => {
            let size = std::fs::metadata(&report.path).map_or(0, |m| m.len());
            tracing::info!(files = report.entries.len(), bytes = size, "library copied");
            (
                Some(format!(
                    "The copy is made: {} ({} files, {} bytes). It holds the library's hub \
                     token and keys: keep it as safe as the library.",
                    report.path.display(),
                    report.entries.len(),
                    size
                )),
                None,
                StatusCode::OK,
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "cannot copy the library");
            (
                None,
                Some(format!(
                    "The copy could not be made: {e}. `shelfgauge copy --to FILE` makes it \
                     elsewhere."
                )),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    };
    page_response(&state, &current, mode, notice, error, status).await
}

/// Restarts shelfgauge once the answer is sent; the answer tells the browser to come
/// back in a few seconds.
fn restarting(state: &AppState) -> Response {
    let back = state.urls().settings_action("server");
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
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::response::Html(body),
    )
        .into_response()
}
