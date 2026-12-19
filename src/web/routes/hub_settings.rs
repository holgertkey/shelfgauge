//! Settings → Hub (V3 Phase 44.1, decision 2): everything about the library on its
//! hub in one place, for admins, in the order it is needed: the hub's address (its
//! own form, applied at once); putting the library on the hub (the registration in
//! the background, Phase 44), right below it; once it is there, its state (usage,
//! probation, the unused date, the operator's notices) and **Change handle**; the
//! other `[hub]` keys (the library's name on the devices, minutes between syncs, the
//! online mark, images; their own form, applied at once); **Change library key**;
//! **Delete the library on the hub**. Each setting keeps its place before and after
//! the registration.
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
use crate::hub::address::read_label;
use crate::hub_client::keys::AccountKey;
use crate::hub_client::library_keys;
use crate::hub_client::store::{self, HubAccount, HubLibrary};
use crate::hub_client::{ClientError, HubUrl};
use crate::profiles::ProfileId;
use crate::profiles::admin_log;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState, blocking};

/// The page's title.
const TITLE: &str = "Hub";

/// The library on its hub as the page shows it.
struct LibraryView {
    hub_url: String,
    handle: String,
    created: String,
    /// How every member's address ends: `.handle@hub`.
    address_end: String,
    /// The library's own address and its `/to#` link (V3 Phase 48).
    address: String,
    to_link: String,
    /// The card's text as written.
    card_name: String,
    card_description: String,
    card_languages: String,
    /// Whether the library takes requests for its catalog (V3 Phase 50).
    on_request: bool,
    /// The library's name, the card's name when none is written.
    default_name: String,
    /// The current key generation (none yet: published at the next round).
    key_generation: Option<u32>,
    /// The hub holds other keys of the library than this computer.
    keys_differ: bool,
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
    /// Days after which the hub deletes a library nobody used, if it does.
    unused_days: Option<u32>,
}

#[derive(Template)]
#[template(path = "settings_hub.html")]
struct HubSettingsPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    /// What the registration in the background does (the page refreshes itself).
    registering: Option<String>,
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
    /// Whether the library's handle can no longer be changed (Change handle is hidden).
    handle_held: bool,
    action: String,
    settings_action: String,
    profiles_action: String,
    devices_action: String,
    /// Settings → Readers from other libraries (V3 Phase 50).
    readers_link: String,
    /// The library's recovery code (V3 Phase 48.1), when it is on its hub.
    recovery: Option<super::hub_recovery::RecoveryView>,
    /// A code just made, shown once.
    new_code: Option<super::hub_recovery::NewCode>,
    /// Restoring a lost library into this one, when it is on no hub.
    restore: Option<super::hub_recovery::RestoreView>,
}

/// The query of `GET /settings/hub`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HubSettingsDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "address" => "The hub's address is saved: put the library on it below.",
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
            "card" => {
                "The card is saved; the hub shows it with the library's next sync (within \
                 a minute or so)."
            }
            "mode" => {
                "Saved; the hub learns it with the library's next sync (within a minute or \
                 so)."
            }
            "keys" => {
                "The library has new keys. They reach the hub with its next sync, signed \
                 by the old ones, so everyone who looked the library up sees a signed \
                 change. Requests sealed to the old keys still open for 30 days."
            }
            "restore_cancelled" => {
                "The restore was cancelled. Whoever started it knows the library's recovery \
                 code: make a new one now (below)."
            }
            "restore_started" => {
                "The restore is started: the hub hands the library out after its delay \
                 (the date is below). Come back then and enter the code again."
            }
            "restore_forgotten" => "The restore is forgotten here.",
            "restored" => {
                "The library is restored: its members, keys and books on the hub are as \
                 before, and it publishes its catalog again. Nobody's notes are kept on \
                 this computer: whoever wants it as their device signs in on My profile → \
                 Phone and devices. Set PINs and passwords on Settings → Profiles, make a \
                 new recovery code, and have the lost computer removed from everyone's \
                 devices."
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

/// What the form that puts the library on `url` shows, with a refusal of the hub's
/// version or its error in `error`.
async fn create_view(
    state: &AppState,
    profile: ProfileId,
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
    let owner_name = super::profiles::user(state, move |_, conn| {
        Ok(crate::profiles::store::get(conn, profile)?.map(|p| p.name))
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
        unused_days: info.limits.unused_library_days.filter(|&days| days > 0),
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
    new_code: Option<super::hub_recovery::NewCode>,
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
        (None, Some(url)) if registering.is_none() => {
            create_view(state, current.id(), &url, &mut error).await?
        }
        _ => None,
    };
    // The library's recovery code (V3 Phase 48.1): the vault's state and a restore
    // someone started, read now (the round reads it too, for every admin page).
    let recovery = match &library {
        Some(library) => {
            let token = library.token.clone();
            let read = call(state, library.hub_url.clone(), move |c| {
                c.vault_state(&token)
            })
            .await?;
            let read = read.ok();
            if let Some(read) = &read {
                state.set_library_recovery(read.recovery);
            }
            Some(super::hub_recovery::recovery_view(state, read.as_ref()).await?)
        }
        None => None,
    };
    let restore = match &library {
        None if registering.is_none() => {
            Some(super::hub_recovery::restore_view(state, &config.hub.url).await?)
        }
        _ => None,
    };
    let urls = state.urls();
    let page = HubSettingsPage {
        layout: layout(state, current, mode).await?,
        notice,
        error: error.or(file_error),
        registering,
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
        library: match library {
            Some(l) => Some(library_view(state, l).await?),
            None => None,
        },
        create,
        on_hub,
        action: urls.settings_hub(),
        settings_action: urls.settings(),
        profiles_action: urls.manage_profiles(),
        devices_action: urls.profile_devices(),
        readers_link: urls.settings_readers(),
        recovery,
        new_code,
        restore,
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// The library as the page shows it, with its card and keys.
async fn library_view(state: &AppState, l: HubLibrary) -> Result<LibraryView, AppError> {
    let (text, generation, differ) = super::profiles::user(state, |_, conn| {
        Ok((
            library_keys::card_text(conn)?,
            library_keys::current(conn)?.map(|k| k.generation),
            library_keys::keys_differ(conn)?,
        ))
    })
    .await?;
    let host = l.hub_url.address_host().to_owned();
    Ok(LibraryView {
        address_end: format!(".{}@{host}", l.handle),
        address: format!("{}@{host}", l.handle),
        to_link: l.hub_url.page(&format!("/to#{}", l.handle)),
        hub_url: l.hub_url.to_string(),
        handle: l.handle,
        created: date(l.created_at),
        card_name: text.name,
        card_description: text.description,
        card_languages: text.languages.join(", "),
        on_request: text.on_request,
        default_name: super::hub::device_name(state),
        key_generation: generation,
        keys_differ: differ,
    })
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
        None,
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
    /// The registering admin's "this computer is my device" box (V3 Phase 53.4).
    #[serde(default)]
    here: String,
    #[serde(default)]
    invite: String,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    card_name: String,
    /// `closed` or `on_request` (V3 Phase 50).
    #[serde(default)]
    mode: String,
    #[serde(default)]
    card_description: String,
    #[serde(default)]
    card_languages: String,
    /// A recovery code typed in (the library's, or the owner's own; V3 Phase 48.1).
    #[serde(default)]
    code: String,
}

/// `POST /settings/hub` (admin): `address` writes the hub's address and `save` the
/// other `[hub]` keys, both applied at once, `handle` changes the library's handle on
/// its hub (these three on this computer only);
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
    if matches!(
        form.action.as_str(),
        "address"
            | "save"
            | "handle"
            | "make_code"
            | "restore_start"
            | "restore_finish"
            | "restore_forget"
    ) {
        local_only(&current)?;
    }
    let library = super::hub::hub_library(&state).await?;
    // A new recovery code is shown on the answer itself, once (never in a URL).
    if let ("make_code", Some(library)) = (form.action.as_str(), &library) {
        return match super::hub_recovery::make_code(&state, library).await? {
            Ok(code) => {
                log_act(
                    &state,
                    &current,
                    admin_log::Act::RecoveryCode,
                    String::new(),
                )
                .await?;
                page_response(
                    &state,
                    &current,
                    mode,
                    Some(
                        "The library has a new recovery code: keep it now, it is shown only \
                         this once. The old code, if any, no longer opens anything."
                            .to_owned(),
                    ),
                    None,
                    StatusCode::OK,
                    Some(code),
                )
                .await
            }
            Err(error) => {
                page_response(
                    &state,
                    &current,
                    mode,
                    None,
                    Some(error),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    None,
                )
                .await
            }
        };
    }
    let outcome = match (form.action.as_str(), library) {
        ("address", Some(_)) => Outcome::Refused(
            "The library is on its hub: delete it there first to use another one.".to_owned(),
        ),
        ("address" | "save", _) => {
            let part = if form.action == "address" {
                Part::Address
            } else {
                Part::Devices
            };
            match save_config(&state, &form, part).await? {
                Ok(true) if part == Part::Address && configured_hub(&state).is_some() => {
                    Outcome::Done("address")
                }
                Ok(true) => Outcome::Done("saved"),
                Ok(false) => Outcome::Done("unchanged"),
                Err(error) => Outcome::Refused(error),
            }
        }
        ("handle", Some(library)) => change_handle(&state, &library, &form.handle).await?,
        ("create", None) => {
            let first = (form.here == "on").then(|| (current.id(), form.owner_name.as_str()));
            create_library(&state, &form.handle, first, form.invite.trim()).await?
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
        ("card", Some(_)) => match library_keys::CardText::from_form(
            &form.card_name,
            &form.card_description,
            &form.card_languages,
        ) {
            Ok(text) => {
                super::profiles::user(&state, move |_, conn| {
                    Ok(library_keys::set_card_text(conn, &text)?)
                })
                .await?;
                state.ask_library_refresh();
                Outcome::Done("card")
            }
            Err(e) => Outcome::Refused(e.to_string()),
        },
        ("mode", Some(_)) => {
            let on_request = match form.mode.as_str() {
                "on_request" => true,
                "closed" => false,
                _ => return Err(AppError::BadRequest("unknown mode".to_owned())),
            };
            super::profiles::user(&state, move |_, conn| {
                Ok(library_keys::set_card_mode(conn, on_request)?)
            })
            .await?;
            tracing::info!(on_request, "the library's mode changed");
            state.ask_library_refresh();
            Outcome::Done("mode")
        }
        ("change_keys", Some(_)) => {
            let generation = super::profiles::user(&state, |_, conn| {
                Ok(library_keys::change_keys(conn, now())?)
            })
            .await?;
            tracing::info!(generation, "library keys changed");
            state.ask_library_refresh();
            Outcome::Done("keys")
        }
        ("cancel_restore", Some(library)) => super::hub_recovery::cancel(&state, &library).await?,
        ("restore_start", None) => {
            // The hub's address first: `config.toml` went with the lost folder.
            let address = match configured_hub(&state) {
                Some(url) if url.to_string() == form.hub_url.trim() => Ok(true),
                _ => save_config(&state, &form, Part::Address).await?,
            };
            match address {
                Ok(_) => {
                    super::hub_recovery::restore_start(&state, &form.handle, &form.code).await?
                }
                Err(error) => Outcome::Refused(error),
            }
        }
        ("restore_finish", None) => super::hub_recovery::restore_finish(&state, &form.code).await?,
        ("restore_forget", None) => super::hub_recovery::restore_forget(&state).await?,
        ("restore_start" | "restore_finish" | "restore_forget", Some(_)) => {
            Outcome::Refused("The library is on the hub already.".to_owned())
        }
        (
            "handle" | "rotate" | "delete" | "card" | "mode" | "change_keys" | "make_code"
            | "cancel_restore",
            None,
        ) => Outcome::Refused("The library is not on the hub yet.".to_owned()),
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    let act = match &outcome {
        Outcome::Done("restore_cancelled") => Some(admin_log::Act::RestoreCancelled),
        Outcome::Done("restore_started") => Some(admin_log::Act::RestoreStarted),
        Outcome::Done("restored") => Some(admin_log::Act::Restored),
        _ => None,
    };
    if let Some(act) = act {
        let detail = match act {
            admin_log::Act::RestoreCancelled => String::new(),
            _ => format!(
                "@{}",
                read_label(&form.handle).unwrap_or_else(|| form.handle.trim().to_owned())
            ),
        };
        log_act(&state, &current, act, detail).await?;
    }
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
                None,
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
    let Some(handle) = read_label(handle) else {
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

/// Which form of the page a save comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The hub's address (`[hub] url`).
    Address,
    /// The other `[hub]` keys.
    Devices,
}

/// Writes the `[hub]` values of the form `part` and applies them to the running
/// program (decision 4: the hub client and the sync worker read them at each call and
/// round; `[server]` stays as started). `Ok(changed)` or a refusal.
async fn save_config(
    state: &AppState,
    form: &HubSettingsForm,
    part: Part,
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
    let old_url = new.hub.url.clone();
    match part {
        Part::Address => new.hub.url = form.hub_url.trim().to_owned(),
        Part::Devices => {
            let Ok(sync) = form.sync_interval.trim().parse::<u32>() else {
                return Ok(Err("The sync interval is a number of minutes.".to_owned()));
            };
            new.hub.instance_name = form.instance_name.trim().to_owned();
            new.hub.sync_interval_minutes = sync;
            new.hub.show_online = form.show_online.is_some();
            new.hub.images = match form.images.as_str() {
                "original" => crate::config::ImageMode::Original,
                "none" => crate::config::ImageMode::None,
                _ => crate::config::ImageMode::Reduced,
            };
        }
    }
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
    /// `Stored: 12.0 MiB of 1.0 GiB`, `Books: 3 of 300`, `Accounts: 2 of 16`, then
    /// today's traffic with other libraries.
    usage: Vec<String>,
    /// Newest first.
    notices: Vec<OperatorNoticeView>,
    /// Probation and the deletion as unused, one sentence each (V3 Phase 44).
    standing: Vec<String>,
    /// Whether the library can no longer change its handle (it was used).
    handle_held: bool,
    /// The names of deleted members nobody gets yet: `olga until 3 Jun 2027`.
    held_names: Vec<String>,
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
            "The library is established on the hub: should it ever be deleted there, its \
             handle is not given to another library soon."
                .to_owned()
        }
        "unestablished" => "The hub's operator took the library's established status away: it is \
             established again after another month online."
            .to_owned(),
        "keys_reset" => "The hub's operator removed the library's keys and card, as asked: the \
                         library published new ones; people who looked the library up before \
                         are warned that its keys changed."
            .to_owned(),
        other => format!("The hub's operator: {other}."),
    }
}

/// The lines about today's traffic with other libraries for "The library on the
/// hub" (V3 Phase 56): what the library received and sent, and its requests the hub
/// refused by a limit, by reason. Never what its people did: the hub does not send
/// it.
fn today_lines(today: &crate::hub::operator::LibraryDay) -> Vec<String> {
    let mut lines = vec![format!(
        "Today with other libraries: {} requests and letters received, {} answers sent, \
         {} replies to letters, {} automatic letters, {} reads of your catalog, {} books \
         shared, {} reads of them",
        today.mailbox_received,
        today.replies,
        today.letters_replied,
        today.letters_automatic,
        today.audience_reads,
        today.copies_shared,
        today.shared_reads
    )];
    if !today.refused.is_empty() {
        let reasons: Vec<String> = (today.refused.iter())
            .map(|(code, n)| format!("{} {n}", refusal_text(code)))
            .collect();
        lines.push(format!(
            "Refused by the hub's limits today: {}",
            reasons.join(", ")
        ));
    }
    lines
}

/// A limit refusal's error code in words.
fn refusal_text(code: &str) -> &str {
    match code {
        "rate_limited" => "too many requests",
        "quota_exceeded" => "over the quota",
        "hub_full" => "the hub full",
        "too_large" => "too large",
        "device_limit" => "too many devices",
        "invite_limit" => "too many invites",
        "mailbox_full" => "a full mailbox",
        "mail_limit" => "too many letters",
        "library_limit" => "too many libraries",
        "book_limit" => "too many book requests",
        other => other,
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
    let held_names = (hub_state.held_names.iter())
        .map(|h| match h.until {
            Some(until) => format!("{} until {}", h.name, date(until)),
            None => format!("{} for good", h.name),
        })
        .collect();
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
    let mut usage_lines = vec![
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
    ];
    usage_lines.extend(today_lines(&hub_state.today));
    Ok(OnHubView {
        error: None,
        hub_notice: info.notice.map(|n| (n.text, date(n.at))),
        suspended: hub_state.suspended,
        usage: usage_lines,
        notices: (hub_state.notices.iter().rev())
            .map(|n| OperatorNoticeView {
                when: date_time(n.at),
                text: notice_text(n, &names),
                reason: n.reason.clone(),
            })
            .collect(),
        standing,
        handle_held: hub_state.handle_held,
        held_names,
        removed: false,
    })
}

/// Puts the library on `[hub] url` with its handle, the owner profile's account and
/// the first library key, after the version check; warns when the hub serves another
/// reader app than this build.
async fn create_library(
    state: &AppState,
    handle: &str,
    first: Option<(ProfileId, &str)>,
    invite: &str,
) -> Result<Outcome, AppError> {
    let Some(url) = configured_hub(state) else {
        return Ok(Outcome::Refused(
            "No hub is set: enter its address above first.".to_owned(),
        ));
    };
    let Some(handle) = read_label(handle) else {
        return Ok(Outcome::Refused(NAME_RULES.to_owned()));
    };
    let first = match first {
        None => None,
        Some((profile, name)) => match read_label(name) {
            Some(name) => Some((profile, name)),
            None => return Ok(Outcome::Refused(NAME_RULES.to_owned())),
        },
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
        let outcome = match register(&state, url, invite, handle, first).await {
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

/// Creates the library on `url` with its handle and the first library key and, with
/// `first`, the account of the admin who registers with this computer as its device
/// and their personal key (V3 Phase 53.4; without it nobody has an account yet): gets a challenge, solves it on every core, sends it; waits out
/// the hub's pauses (`registration_paused`, its `Retry-After`) up to
/// [`REGISTER_PATIENCE`]; never registers again after a refusal. `Ok(Err(text))` is
/// a refusal for the person.
async fn register(
    state: &AppState,
    url: HubUrl,
    invite: Option<String>,
    handle: String,
    first: Option<(ProfileId, String)>,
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
        let (sent_invite, sent_handle, sent_name) = (
            invite.clone(),
            handle.clone(),
            first.as_ref().map(|(_, name)| name.clone()),
        );
        let created = match call(state, url.clone(), move |c| {
            c.create_library(
                sent_invite.as_deref(),
                &sent_handle,
                sent_name.as_deref(),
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
        let account = match (&first, &created.device) {
            (Some((profile, name)), Some(device)) => Some(store::FirstAccount {
                profile: *profile,
                name: name.clone(),
                key: AccountKey::generate().map_err(random_error)?,
                personal: crate::hub_client::keys::PersonalKey::generate().map_err(random_error)?,
                device: device.clone(),
            }),
            _ => None,
        };
        let handle = handle.clone();
        let label = crate::hub_client::sync::device_label(&device_name(state));
        let named = account.clone();
        let library_id = created.library;
        super::profiles::user(state, move |_, conn| {
            store::save_library(
                conn,
                &url,
                library_id,
                &handle,
                &created.token,
                &library_key,
                account.as_ref(),
                now(),
            )?;
            if let Some(first) = &account {
                admin_log::record(
                    conn,
                    Some(first.profile),
                    admin_log::Act::DeviceHereOn,
                    &first.name,
                    now(),
                )?;
            }
            Ok(store::set_unused_delete_at(conn, created.unused_delete_at)?)
        })
        .await?;
        // The computer's name on the person's list of devices, sealed under the
        // account key; a failure leaves it unnamed.
        if let Some(first) = named {
            let url = configured_hub(state);
            if let (Some(url), Ok(sealed)) = (
                url,
                crate::hub_client::keys::seal_device_name(&first.key, &label),
            ) {
                let (token, id) = (first.device.token.clone(), first.device.device);
                if let Ok(Err(e)) =
                    call(state, url, move |c| c.rename_device(&token, id, &sealed)).await
                {
                    tracing::info!(error = %e, "cannot name this computer's device");
                }
            }
        }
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

/// Writes a privileged act of `current` to the admin log (V3 Phase 53.4).
pub(crate) async fn log_act(
    state: &AppState,
    current: &CurrentProfile,
    act: admin_log::Act,
    detail: String,
) -> Result<(), AppError> {
    let by = current.id();
    super::profiles::user(state, move |_, conn| {
        Ok(admin_log::record(conn, Some(by), act, &detail, now())?)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todays_refusals_are_told_in_words() {
        let mut today = crate::hub::operator::LibraryDay {
            mailbox_received: 2,
            letters_replied: 1,
            letters_automatic: 4,
            ..Default::default()
        };
        assert_eq!(today_lines(&today).len(), 1, "no refusals, no line");
        today.refused.insert("rate_limited".into(), 3);
        today.refused.insert("mailbox_full".into(), 1);
        let lines = today_lines(&today);
        assert!(
            lines[0].contains("2 requests and letters received"),
            "{lines:?}"
        );
        assert!(
            lines[0].contains("1 replies to letters, 4 automatic letters"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            "Refused by the hub's limits today: a full mailbox 1, too many requests 3"
        );
    }
}
