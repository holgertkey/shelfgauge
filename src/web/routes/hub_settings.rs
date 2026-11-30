//! Settings → Hub (V3 Phase 44.1, decision 2): everything about the library on its
//! hub in one place, for admins. The `[hub]` keys of `config.toml` (the hub's
//! address, the library's name on the devices, minutes between syncs, the online
//! mark, images), applied at once; putting the library on the hub (the registration
//! in the background, Phase 44); its state there (usage, probation, the unused date,
//! the operator's notices); **Change handle**; **Change library key**; **Delete the
//! library on the hub**; and, until the first phone is paired, the steps of a first
//! connection (decision 5).
//!
//! Rights as before the move: the `[hub]` keys and the handle change only on this
//! computer (they were on Settings → Server and hub); the registration, the key and
//! the deletion wherever an admin page opens (from another device with
//! `[server] remote_admin`). `hub.url` cannot change while the library is on its hub:
//! the page points to **Delete the library on this hub** first.

use askama::Template;
use axum::extract::rejection::FormRejection;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::hub::{
    NAME_RULES, Outcome, call, configured_hub, device_name, random_error, suggest_label,
    version_refusal,
};
use super::server_settings::{file_config, local_only};
use super::{date, date_time, render};
use crate::annotations::now;
use crate::config::Config;
use crate::config::edit::{edit_restart_keys, file_hash, read, write};
use crate::hub::address::normalize_label;
use crate::hub_client::keys::AccountKey;
use crate::hub_client::store::{self, HubAccount, HubLibrary};
use crate::hub_client::{ClientError, HubUrl};
use crate::profiles::ProfileId;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState, blocking};

/// The page's title.
const TITLE: &str = "Hub";

/// The steps of a first connection (decision 5), each done or not.
#[derive(Debug, Clone, Default)]
pub(crate) struct HubSteps {
    /// A hub's address is set.
    pub(crate) address: bool,
    /// The library is on the hub.
    pub(crate) on_hub: bool,
    /// The owner has paired a phone (or another device).
    pub(crate) paired: bool,
    /// Settings → Hub.
    pub(crate) hub_link: String,
    /// My profile → Phone and devices.
    pub(crate) devices_link: String,
}

impl HubSteps {
    /// Whether every step is done (the list is then not shown).
    pub(crate) fn all_done(&self) -> bool {
        self.address && self.on_hub && self.paired
    }
}

/// The library on its hub as the page shows it.
struct LibraryView {
    hub_url: String,
    handle: String,
    created: String,
    /// How every member's address ends: `.handle@hub`.
    address_end: String,
}

/// What the form that creates the library needs.
struct CreateView {
    hub_url: String,
    /// The hub's name in addresses.
    host: String,
    handle: String,
    owner_name: String,
    /// Whether the hub asks for a hub invite code.
    invite: bool,
    /// Whether the hub creates no libraries at all.
    closed: bool,
    /// The operator's name and contact, if the hub says them.
    operator: Option<String>,
    /// The hub's terms page, if it has terms.
    terms: Option<String>,
}

#[derive(Template)]
#[template(path = "settings_hub.html")]
struct HubSettingsPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    /// What the registration in the background does (the page refreshes itself).
    registering: Option<String>,
    /// Shown while not every step is done.
    steps: Option<HubSteps>,
    /// On another device: the `[hub]` keys and the handle are shown, not changed.
    remote: bool,
    rev: String,
    hub_url: String,
    /// The library is on its hub: `hub.url` is locked.
    hub_locked: bool,
    instance_name: String,
    sync_interval: u32,
    show_online: bool,
    /// `[hub] images`: `reduced`, `original` or `none`.
    images: &'static str,
    library: Option<LibraryView>,
    create: Option<CreateView>,
    /// The library as its hub sees it, when it is on one.
    on_hub: Option<OnHubView>,
    /// Whether the library holds its handle on the hub (Change handle is hidden).
    handle_held: bool,
    action: String,
    settings_action: String,
    profiles_action: String,
}

/// The query of `GET /settings/hub`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HubSettingsDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "saved" => "Saved: shelfgauge uses it now.",
            "unchanged" => "Nothing changed.",
            "registering" => REGISTERING_TEXT,
            "created" => {
                "The library is on the hub. Pair your phone on My profile → Phone and \
                 devices, or with Read on phone on a book’s page; Settings → Profiles \
                 invites the others."
            }
            "handle" => {
                "The handle changed: every member's address ends in the new one now. Tell \
                 them; their devices stay signed in. The days online count again from \
                 today."
            }
            "deleted" => {
                "The library was deleted on the hub. Your marks and positions here are \
                 unchanged."
            }
            "rotated" => {
                "The library has a new key: books sent from now on use it, and it reaches \
                 every member’s devices with the next sync. Books sent before still open."
            }
            _ => return None,
        }
        .to_owned(),
    )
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

/// The steps of a first connection as they stand (one hub call for the owner's
/// devices once the library is on its hub); `None` when the hub cannot tell whether a
/// device is paired (the list is then not shown, rather than shown wrongly).
pub(crate) async fn steps(state: &AppState, library: Option<&HubLibrary>) -> Option<HubSteps> {
    let urls = state.urls();
    let paired = match library {
        Some(library) => {
            let token = library.token.clone();
            match call(state, library.hub_url.clone(), move |c| {
                c.owner_devices(&token)
            })
            .await
            {
                Ok(Ok(devices)) => !devices.is_empty(),
                _ => return None,
            }
        }
        None => false,
    };
    Some(HubSteps {
        address: library.is_some() || configured_hub(state).is_some(),
        on_hub: library.is_some(),
        paired,
        hub_link: urls.settings_hub(),
        devices_link: urls.profile_devices(),
    })
}

/// What the form that puts the library on `url` shows, with a refusal of the hub's
/// version or its error in `error`.
async fn create_view(
    state: &AppState,
    url: &HubUrl,
    error: &mut Option<String>,
) -> Result<Option<CreateView>, AppError> {
    let info = match call(state, url.clone(), |c| c.info()).await? {
        Ok(info) => info,
        Err(e) => {
            *error = error.take().or(Some(e.user_text()));
            return Ok(None);
        }
    };
    let operator = info.operator.as_ref().and_then(|o| {
        let text = [o.name.as_str(), o.contact.as_str()]
            .iter()
            .filter(|t| !t.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        (!text.is_empty()).then_some(text)
    });
    let terms = info
        .operator
        .as_ref()
        .filter(|o| o.terms)
        .map(|_| url.page("/terms"));
    let owner_name = super::profiles::user(state, |_, conn| {
        Ok(crate::profiles::store::get(conn, ProfileId::OWNER)?.map(|p| p.name))
    })
    .await?
    .unwrap_or_default();
    if let Some(refusal) = version_refusal(&info) {
        *error = error.take().or(Some(refusal));
    }
    Ok(Some(CreateView {
        hub_url: url.to_string(),
        host: url.address_host().to_owned(),
        // From the library's name, if it has one; else the admin types it.
        handle: suggest_label(&device_name(state), ""),
        owner_name: suggest_label(&owner_name, "admin"),
        invite: info.registration == "invite",
        closed: info.registration == "closed",
        operator,
        terms,
    }))
}

/// The page with `notice` or `error`, answered with `status`.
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
    let mut error = error;
    let registering = match &*state.registering() {
        Registering::Running(text) if library.is_none() => Some(text.clone()),
        Registering::Refused(text) if library.is_none() => {
            error = error.or(Some(text.clone()));
            None
        }
        _ => None,
    };
    // `?done=registering` stays in the URL the page refreshes: once the registration
    // is over it says what came of it (the library, or the refusal alone).
    let notice = match notice {
        _ if registering.is_some() => None,
        Some(text) if text == REGISTERING_TEXT => library.as_ref().and(done_text(Some("created"))),
        other => other,
    };
    if library.is_none() {
        error = error.or(removed_text(state).await?);
    }
    let create = match (&library, configured_hub(state)) {
        (None, Some(url)) if registering.is_none() => create_view(state, &url, &mut error).await?,
        _ => None,
    };
    // Unknown while the hub cannot be reached: no list then.
    let steps = match &on_hub {
        Some(view) if view.error.is_some() => None,
        _ => steps(state, library.as_ref()).await,
    };
    let urls = state.urls();
    let page = HubSettingsPage {
        layout: layout(state, current, mode).await?,
        notice,
        error: error.or(file_error),
        registering,
        steps: steps.filter(|s| !s.all_done()),
        remote: current.remote,
        rev,
        hub_url: library
            .as_ref()
            .map_or(config.hub.url.clone(), |l| l.hub_url.to_string()),
        hub_locked: library.is_some(),
        instance_name: config.hub.instance_name.clone(),
        sync_interval: config.hub.sync_interval_minutes,
        show_online: config.hub.show_online,
        images: config.hub.images.as_str(),
        handle_held: on_hub.as_ref().is_some_and(|v| v.handle_held),
        library: library.map(|l| LibraryView {
            address_end: format!(".{}@{}", l.handle, l.hub_url.address_host()),
            hub_url: l.hub_url.to_string(),
            handle: l.handle,
            created: date(l.created_at),
        }),
        create,
        on_hub,
        action: urls.settings_hub(),
        settings_action: urls.settings(),
        profiles_action: format!("{}#profiles", urls.settings()),
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// `GET /settings/hub` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Query<HubSettingsDone>,
) -> Result<Response, AppError> {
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

/// The form of `POST /settings/hub`; `action` says what to do. Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct HubSettingsForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    rev: String,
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
    #[serde(default)]
    owner_name: String,
    #[serde(default)]
    invite: String,
    #[serde(default)]
    confirm: String,
}

/// `POST /settings/hub` (admin): `save` writes the `[hub]` keys and applies them,
/// `handle` changes the library's handle on its hub (both on this computer only);
/// `create` puts the library on the hub, `rotate` gives it a new key, `delete`
/// deletes it on the hub. Refusals show the page again with the reason.
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<HubSettingsForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let mode = SidebarMode::from_headers(&headers);
    if matches!(form.action.as_str(), "save" | "handle") {
        local_only(&current)?;
    }
    let library = super::hub::hub_library(&state).await?;
    let outcome = match (form.action.as_str(), library) {
        ("save", _) => match save_config(&state, &form).await? {
            Ok(true) => Outcome::Done("saved"),
            Ok(false) => Outcome::Done("unchanged"),
            Err(error) => Outcome::Refused(error),
        },
        ("handle", Some(library)) => change_handle(&state, &library, &form.handle).await?,
        ("create", None) => {
            create_library(&state, &form.handle, &form.owner_name, form.invite.trim()).await?
        }
        ("create", Some(_)) => Outcome::Refused("The library is on the hub already.".to_owned()),
        ("rotate", Some(_)) => {
            let key = AccountKey::generate().map_err(random_error)?;
            let key_id = super::profiles::user(&state, move |_, conn| {
                Ok(store::add_library_key(conn, &key, now())?)
            })
            .await?;
            tracing::info!(key_id, "library key changed");
            Outcome::Done("rotated")
        }
        ("delete", Some(library)) => {
            if form.confirm != library.handle {
                Outcome::Refused("Type the library’s handle to confirm the deletion.".to_owned())
            } else {
                delete_library(&state, library).await?
            }
        }
        ("handle" | "rotate" | "delete", None) => {
            Outcome::Refused("The library is not on the hub yet.".to_owned())
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    match outcome {
        Outcome::Done(done) => Ok(Redirect::to(&format!(
            "{}?done={done}",
            state.urls().settings_hub()
        ))
        .into_response()),
        Outcome::Refused(error) => {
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
    }
}

/// Changes the library's handle on its hub to `handle`, and here.
async fn change_handle(
    state: &AppState,
    library: &HubLibrary,
    handle: &str,
) -> Result<Outcome, AppError> {
    let Some(handle) = normalize_label(handle) else {
        return Ok(Outcome::Refused(NAME_RULES.to_owned()));
    };
    let token = library.token.clone();
    let sent = handle.clone();
    match call(state, library.hub_url.clone(), move |c| {
        c.set_handle(&token, &sent)
    })
    .await?
    {
        Ok(()) => {
            super::profiles::user(state, move |_, conn| Ok(store::set_handle(conn, &handle)?))
                .await?;
            tracing::info!("library handle changed");
            Ok(Outcome::Done("handle"))
        }
        Err(e) => Ok(Outcome::Refused(e.user_text())),
    }
}

/// Writes the form's `[hub]` values and applies them to the running program
/// (decision 4: the hub client and the sync worker read them at each call and
/// round; `[server]` stays as started). `Ok(changed)` or a refusal.
async fn save_config(
    state: &AppState,
    form: &HubSettingsForm,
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
        Err(e) => return Ok(Err(format!("config.toml is not valid TOML ({e})."))),
    };
    let Ok(sync) = form.sync_interval.trim().parse::<u32>() else {
        return Ok(Err("The sync interval is a number of minutes.".to_owned()));
    };
    let old_url = new.hub.url.clone();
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
    let mut running = match Config::from_toml(&edited, &path) {
        Ok((config, _)) => config,
        Err(e) => {
            return Ok(Err(e
                .to_string()
                .replace(&path.display().to_string(), "config.toml")));
        }
    };
    write(&path, &edited).map_err(|e| AppError::Internal(e.to_string()))?;
    // `[server]` stays as started (with the command-line overrides).
    running.server = state.server().clone();
    state.live_config().set(running);
    if new.hub.url != old_url {
        // A refusal of the previous hub says nothing about this one.
        let mut registering = state.registering();
        if matches!(*registering, Registering::Refused(_)) {
            *registering = Registering::Idle;
        }
    }
    tracing::info!("hub settings saved and applied");
    Ok(Ok(true))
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
    let fetched = call(state, url, move |c| {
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

/// Puts the library on `[hub] url` with its handle, the owner profile's account and
/// the first library key, after the version check; warns when the hub serves another
/// reader app than this build.
async fn create_library(
    state: &AppState,
    handle: &str,
    owner_name: &str,
    invite: &str,
) -> Result<Outcome, AppError> {
    let Some(url) = configured_hub(state) else {
        return Ok(Outcome::Refused(
            "No hub is set: enter its address above first.".to_owned(),
        ));
    };
    let (Some(handle), Some(owner_name)) = (normalize_label(handle), normalize_label(owner_name))
    else {
        return Ok(Outcome::Refused(NAME_RULES.to_owned()));
    };
    let info = match call(state, url.clone(), |c| c.info()).await? {
        Ok(info) => info,
        Err(e) => return Ok(Outcome::Refused(e.user_text())),
    };
    if let Some(refusal) = version_refusal(&info) {
        return Ok(Outcome::Refused(refusal));
    }
    if info.version.split('+').next() == crate::VERSION.split('+').next() {
        let checked = url.clone();
        match blocking(move || crate::hub::check::check(&checked)).await? {
            Ok(report) if !report.matches() => tracing::warn!(
                differing = report.differing.len(),
                missing = report.missing.len(),
                "the hub serves a reader app that differs from this build"
            ),
            Ok(_) => {}
            Err(e) => tracing::info!(error = %e, "cannot check the hub's reader app"),
        }
    }
    if info.registration == "invite" && invite.is_empty() {
        return Ok(Outcome::Refused(
            ClientError::Hub {
                retry_after: None,
                status: 403,
                code: "invite_required".to_owned(),
                message: String::new(),
            }
            .user_text(),
        ));
    }
    if info.registration == "closed" {
        return Ok(Outcome::Refused(
            "This hub creates no new libraries (its operator closed registration).".to_owned(),
        ));
    }
    {
        let mut registering = state.registering();
        if matches!(*registering, Registering::Running(_)) {
            return Ok(Outcome::Refused(
                "The library is being put on the hub already; wait for it.".to_owned(),
            ));
        }
        *registering = Registering::Running(REGISTERING_TEXT.to_owned());
    }
    let invite = (!invite.is_empty()).then(|| invite.to_owned());
    // In the background (decision 10): the proof of work takes seconds, a pause of the
    // hub up to an hour.
    let state = state.clone();
    tokio::spawn(async move {
        let outcome = match register(&state, url, invite, handle, owner_name).await {
            Ok(Ok(())) => Registering::Idle,
            Ok(Err(text)) => {
                tracing::info!("the hub refused to create the library");
                Registering::Refused(text)
            }
            Err(e) => {
                tracing::error!(error = ?e, "putting the library on the hub failed");
                Registering::Refused(
                    "Putting the library on the hub failed (see the log).".to_owned(),
                )
            }
        };
        *state.registering() = outcome;
    });
    Ok(Outcome::Done("registering"))
}

/// The library's registration on its hub (V3 Phase 44, decision 10).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Registering {
    /// None runs, or the last one succeeded.
    #[default]
    Idle,
    /// One runs; what it does.
    Running(String),
    /// The last one was refused, with the reason (shown until the next one).
    Refused(String),
}

/// What the page shows while the registration starts.
const REGISTERING_TEXT: &str =
    "Putting the library on the hub: this takes a few seconds (the page updates by itself)…";

/// How long a registration waits out pauses of the hub, all together.
const REGISTER_PATIENCE: std::time::Duration = std::time::Duration::from_secs(3600);

/// How often a refused proof of work is tried again with a new challenge (it took
/// too long on a very slow computer).
const PROOF_RETRIES: u32 = 2;

/// Creates the library on `url` with its handle, the owner profile's account and the
/// first library key: gets a challenge, solves it on every core, sends it; waits out
/// the hub's pauses (`registration_paused`, its `Retry-After`) up to
/// [`REGISTER_PATIENCE`]; never registers again after a refusal. `Ok(Err(text))` is
/// a refusal for the person.
async fn register(
    state: &AppState,
    url: HubUrl,
    invite: Option<String>,
    handle: String,
    owner_name: String,
) -> Result<Result<(), String>, AppError> {
    let deadline = std::time::Instant::now() + REGISTER_PATIENCE;
    let mut proof_retries = 0;
    loop {
        let challenge = match call(state, url.clone(), |c| c.registration_challenge()).await? {
            Ok(challenge) => challenge,
            Err(e) => match paused(&e) {
                Some(wait) => {
                    if let Err(text) = wait_out(state, wait, deadline).await {
                        return Ok(Err(text));
                    }
                    continue;
                }
                None => return Ok(Err(e.user_text())),
            },
        };
        let proof = match challenge {
            None => None,
            Some(challenge) => {
                tracing::info!(
                    bits = challenge.bits,
                    "registering on the hub: solving its proof of work, this takes a few seconds"
                );
                *state.registering() = Registering::Running(
                    "Putting the library on the hub: solving its proof of work, a few \
                     seconds (the page updates by itself)…"
                        .to_owned(),
                );
                let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
                let started = std::time::Instant::now();
                let Some(proof) = blocking(move || challenge.solve(threads)).await? else {
                    return Ok(Err(
                        "The hub asks for more work than shelfgauge does for a new library; \
                         tell its operator."
                            .to_owned(),
                    ));
                };
                tracing::info!(
                    millis = started.elapsed().as_millis() as u64,
                    "proof of work solved"
                );
                Some(proof)
            }
        };
        let (sent_invite, sent_handle, sent_name) =
            (invite.clone(), handle.clone(), owner_name.clone());
        let created = match call(state, url.clone(), move |c| {
            c.create_library(
                sent_invite.as_deref(),
                &sent_handle,
                &sent_name,
                proof.as_ref(),
            )
        })
        .await?
        {
            Ok(created) => created,
            Err(e) => {
                if let Some(wait) = paused(&e) {
                    if let Err(text) = wait_out(state, wait, deadline).await {
                        return Ok(Err(text));
                    }
                    continue;
                }
                if e.code() == Some("invalid_proof") && proof_retries < PROOF_RETRIES {
                    proof_retries += 1;
                    continue;
                }
                return Ok(Err(e.user_text()));
            }
        };
        let library_key = AccountKey::generate().map_err(random_error)?;
        let owner_key = AccountKey::generate().map_err(random_error)?;
        let (handle, owner_name) = (handle.clone(), owner_name.clone());
        super::profiles::user(state, move |_, conn| {
            store::save_library(
                conn,
                &url,
                created.library,
                &handle,
                &created.token,
                &library_key,
                ProfileId::OWNER,
                created.owner,
                &owner_key,
                &owner_name,
                now(),
            )?;
            Ok(store::set_unused_delete_at(conn, created.unused_delete_at)?)
        })
        .await?;
        tracing::info!("library created on the hub");
        return Ok(Ok(()));
    }
}

/// What the pages say after the hub deleted the library as unused (decision 7), if
/// it did and it was not put on a hub again.
pub(crate) async fn removed_text(state: &AppState) -> Result<Option<String>, AppError> {
    let removed = super::profiles::user(state, |_, conn| Ok(store::removed_unused(conn)?)).await?;
    Ok(removed.map(|(_, days)| {
        format!(
            "This library was removed from the hub because it was not used for {days} \
             days. Put it on the hub again below when someone is going to sign in."
        )
    }))
}

/// How long the hub asks to wait, if `e` is its pause of registration.
fn paused(e: &ClientError) -> Option<std::time::Duration> {
    match e {
        ClientError::Hub {
            code, retry_after, ..
        } if code == "registration_paused" => Some(std::time::Duration::from_secs(
            retry_after.unwrap_or(60).clamp(1, 3600),
        )),
        _ => None,
    }
}

/// Waits `wait` for the hub's pause to end, telling the page; `Err` when it would end
/// after `deadline`.
async fn wait_out(
    state: &AppState,
    wait: std::time::Duration,
    deadline: std::time::Instant,
) -> Result<(), String> {
    if std::time::Instant::now() + wait > deadline {
        return Err("This hub creates no new libraries for now; try again later.".to_owned());
    }
    tracing::info!(
        secs = wait.as_secs(),
        "the hub pauses its registration; trying again later"
    );
    *state.registering() = Registering::Running(format!(
        "The hub creates no new libraries for now; shelfgauge tries again at {} (the page \
         updates by itself)…",
        date_time(now() + wait.as_secs() as i64)
    ));
    tokio::time::sleep(wait).await;
    Ok(())
}

/// Deletes the library on the hub after a last sync of every account, then forgets
/// it here (marks stay).
async fn delete_library(state: &AppState, library: HubLibrary) -> Result<Outcome, AppError> {
    let accounts = super::profiles::user(state, |_, conn| Ok(store::accounts(conn)?)).await?;
    for account in accounts.into_iter().filter(HubAccount::on_hub) {
        if let Err(e) = crate::web::hub_sync::sync_account(state, library.clone(), account).await? {
            tracing::info!(error = %e, "a last sync before deleting the library failed");
        }
    }
    let token = library.token.clone();
    match call(state, library.hub_url.clone(), move |c| {
        c.delete_library(&token)
    })
    .await?
    {
        Ok(()) | Err(ClientError::Hub { status: 401, .. }) => {}
        Err(e) => return Ok(Outcome::Refused(e.user_text())),
    }
    super::profiles::user(state, |_, conn| Ok(store::forget_library(conn)?)).await?;
    tracing::info!("library deleted on the hub");
    Ok(Outcome::Done("deleted"))
}
