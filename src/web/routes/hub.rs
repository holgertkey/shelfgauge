//! My profile → Phone and devices: this profile's account on the library's hub
//! (Phase 30; the library-wide part moved to Settings → Hub in V3 Phase 44.1,
//! [`super::hub_settings`]), and the helpers both pages share.
//!
//! Any profile with an account sees its address and the last sync, and syncs now. A
//! person may make this computer one of their devices (**Sign in to the hub on this
//! computer**, V3 Phase 53.4, [`super::hub_here`]); then they pair their phone, see
//! and remove their devices, change the name part of their address, their hub
//! password (derived on this computer, [`shelfgauge_core::password`]) and their
//! recovery code here. Before the library is on a hub an admin gets the way to
//! Settings → Hub.
//!
//! Hub calls are blocking HTTP and run on a blocking thread. The pairing link (which
//! carries the account key in its fragment) appears only in page bodies sent with
//! `no-store`, never in a URL or a log; form bodies (passwords) are never logged.

use askama::Template;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::{date, date_time, render};
use crate::hub::address::{normalize_label, read_label};
use crate::hub_client::keys;
use crate::hub_client::store::{self, HubAccount, HubLibrary};
use crate::hub_client::{ClientError, HubClient, HubUrl};
use crate::profiles::ProfileId;
use crate::profiles::admin_log;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState, blocking, qr};

/// The page's title.
const TITLE: &str = "Phone and devices";

/// The library on its hub as the page shows it.
struct LibraryView {
    hub_url: String,
    handle: String,
    /// The hub's name in addresses (`hub.shelfgauge.org`).
    host: String,
    created: String,
}

/// This profile's account as the page shows it.
struct AccountView {
    /// `name.handle@hub`, once the name is known.
    address: Option<String>,
    /// This computer is one of the person's devices.
    here: bool,
    /// The former owner of a library of 0.27, before the next sync makes this
    /// computer their device.
    moving: bool,
    /// Whether the account has a hub password (known only with `here`).
    has_password: bool,
    /// A pending invite: "invited until <date>" or "password reset until <date>".
    pending: Option<String>,
    gone: bool,
    synced: Option<String>,
    sync_error: Option<String>,
}

/// A device of the person's account as the page shows it.
struct DeviceView {
    id: i64,
    /// This computer.
    this: bool,
    name: String,
    paired: String,
    last_seen: String,
}

#[derive(Template)]
#[template(path = "hub.html")]
struct HubPage {
    layout: Layout,
    notice: Option<String>,
    error: Option<String>,
    /// The configured hub (`[hub] url`).
    configured: Option<String>,
    admin: bool,
    library: Option<LibraryView>,
    account: Option<AccountView>,
    devices: Vec<DeviceView>,
    /// Why the device list is missing.
    devices_error: Option<String>,
    min_password: usize,
    action: String,
    profile_action: String,
    settings_hub_action: String,
    /// A recovery code just made, shown once.
    code: Option<String>,
}

#[derive(Template)]
#[template(path = "hub_code.html")]
struct CodePage {
    layout: Layout,
    /// The pairing link.
    code: String,
    /// The QR code of `code` (inline SVG).
    qr: String,
    /// When the link expires.
    expires: Option<String>,
    back: String,
}

/// The query of `GET /profile/devices`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HubDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "synced" => "Synced with the hub.",
            "removed" => "The device was removed from your hub account.",
            "renamed" => "Your address on the hub changed.",
            "password" => "Your hub password is set: sign in with it in the hub reader.",
            "here" => {
                "This computer is one of your devices now: your marks and reading \
                       positions made here reach your other devices."
            }
            "left" => {
                "This computer is no longer one of your devices: your personal key \
                       is gone from it. Your notes made here stay here."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// The name the admin gave this library for the members' devices, or empty: the
/// devices then show its short address (`@handle`).
pub(crate) fn device_name(state: &AppState) -> String {
    state.config().hub.instance_name.clone()
}

/// How this library marks the shelf items it writes (`instance`): its id on the hub,
/// which a rename or a new handle leaves as it is, so it knows its own book files when
/// a device puts one back on the shelf.
pub(crate) fn shelf_mark(library: &HubLibrary) -> String {
    library.library_id.to_string()
}

/// A handle or name suggested from `text`: lower case ASCII letters and digits, other
/// characters as `-`, at least the format's minimum, `fallback` if nothing is left.
pub(crate) fn suggest_label(text: &str, fallback: &str) -> String {
    let mut label = String::new();
    for c in text.trim().chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            label.push(c);
        } else if !label.ends_with('-') && !label.is_empty() {
            label.push('-');
        }
    }
    let mut label: String = label.trim_matches('-').chars().take(32).collect();
    label = label.trim_end_matches('-').to_owned();
    normalize_label(&label).unwrap_or_else(|| fallback.to_owned())
}

/// The hub of `[hub] url`, if one is set.
pub(crate) fn configured_hub(state: &AppState) -> Option<HubUrl> {
    HubUrl::parse(&state.config().hub.url).ok()
}

/// The library on its hub, if it was created there.
pub(crate) async fn hub_library(state: &AppState) -> Result<Option<HubLibrary>, AppError> {
    super::profiles::user(state, move |_, conn| Ok(store::library(conn)?)).await
}

pub(super) async fn hub_account(
    state: &AppState,
    profile: ProfileId,
) -> Result<Option<HubAccount>, AppError> {
    super::profiles::user(state, move |_, conn| Ok(store::account(conn, profile)?)).await
}

/// Runs a hub call on a blocking thread, with the kept client of the hub at `url`
/// ([`AppState::hub_client`]).
pub(super) async fn call<T: Send + 'static>(
    state: &AppState,
    url: HubUrl,
    f: impl FnOnce(&HubClient) -> Result<T, ClientError> + Send + 'static,
) -> Result<Result<T, ClientError>, AppError> {
    let client = state.hub_client(&url);
    blocking(move || f(&client)).await
}

pub(crate) use crate::hub_client::version_refusal;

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

fn pending_text(account: &HubAccount) -> Option<String> {
    let invite = account.invite.as_ref()?;
    Some(match invite.kind {
        store::InviteKind::New => format!("Invited, until {}", date(invite.expires_at)),
        store::InviteKind::Reset => {
            format!("Password reset sent, until {}", date(invite.expires_at))
        }
    })
}

/// The page with `notice` or `error` (and a recovery `code` just made), answered with
/// `status`.
async fn page_response(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    notice: Option<String>,
    error: Option<String>,
    status: StatusCode,
    code: Option<String>,
) -> Result<Response, AppError> {
    let library = hub_library(state).await?;
    let mut account = hub_account(state, current.id()).await?;
    let configured = configured_hub(state);
    let admin = current.is_admin();
    let mut error = error;
    if library.is_none() && admin {
        error = error.or(super::hub_settings::removed_text(state).await?);
    }
    let mut devices = Vec::new();
    let mut devices_error = None;
    let mut has_password = false;
    if let (Some(library), Some(held)) = (&library, &account)
        && let Some((own, token)) = held.device.clone()
    {
        let key = held.key.clone();
        let listed = call(state, library.hub_url.clone(), move |c| {
            let devices = c.devices(&token)?;
            let password = match c.bundle(&token) {
                Ok(_) => true,
                Err(ClientError::Hub { status: 404, .. }) => false,
                Err(e) => return Err(e),
            };
            Ok((devices, password))
        })
        .await?;
        match listed {
            Ok((list, password)) => {
                has_password = password;
                devices = list
                    .into_iter()
                    .map(|d| DeviceView {
                        id: d.id,
                        this: d.id == own,
                        name: d
                            .name
                            .as_deref()
                            .and_then(|n| keys::open_device_name(&key, n))
                            .unwrap_or_else(|| "Unnamed device".to_owned()),
                        paired: date(d.created_at),
                        last_seen: date_time(d.last_seen_at),
                    })
                    .collect();
            }
            // The person removed this computer elsewhere: it is no longer their
            // device, here at once rather than at the next keep-alive.
            Err(e) if e.is_unauthorized() => {
                let (st, profile) = (state.clone(), current.id());
                blocking(move || crate::hub_client::sync::signed_out(st.userdata(), profile))
                    .await??;
                account = hub_account(state, current.id()).await?;
            }
            Err(e) => devices_error = Some(e.user_text()),
        }
    }
    let urls = state.urls();
    let page = HubPage {
        layout: layout(state, current, mode).await?,
        notice,
        error,
        configured: configured.map(|u| u.to_string()),
        admin,
        account: account.map(|a| AccountView {
            address: (a.name.as_ref())
                .zip(library.as_ref())
                .map(|(name, l)| l.hub_url.address_of(name, &l.handle)),
            here: a.on_this_computer && a.device.is_some(),
            moving: a.hub_owner && a.device.is_none(),
            has_password,
            pending: pending_text(&a),
            gone: a.gone_at.is_some(),
            synced: a.synced_at.map(date_time),
            sync_error: a.sync_error,
        }),
        library: library.map(|l| LibraryView {
            hub_url: l.hub_url.to_string(),
            host: l.hub_url.address_host().to_owned(),
            handle: l.handle,
            created: date(l.created_at),
        }),
        devices,
        devices_error,
        min_password: shelfgauge_core::password::MIN_PASSWORD_CHARS,
        action: urls.profile_devices(),
        profile_action: urls.my_profile(),
        settings_hub_action: urls.settings_hub(),
        code,
    };
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

/// `GET /profile/hub`, the old address of Phone and devices (links in notices and
/// docs): `303` to `/profile/devices` with the same query.
pub(crate) async fn old_page(State(state): State<AppState>, uri: axum::http::Uri) -> Redirect {
    let target = state.urls().profile_devices();
    Redirect::to(&match uri.query() {
        Some(query) => format!("{target}?{query}"),
        None => target,
    })
}

/// `GET /profile/devices`: My profile → Phone and devices.
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<HubDone>, QueryRejection>,
) -> Result<Response, AppError> {
    let done = query.map(|Query(d)| d).unwrap_or_default();
    let mode = SidebarMode::from_headers(&headers);
    page_response(
        &state,
        &current,
        mode,
        done_text(done.done.as_deref()),
        None,
        StatusCode::OK,
        None,
    )
    .await
}

/// The pairing link of a person's phone with its QR code.
pub(crate) async fn pair_page(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    link: String,
    expires: Option<String>,
    back: String,
) -> Result<Response, AppError> {
    let qr = qr::svg(&link, "QR code of the pairing link")
        .ok_or_else(|| AppError::Internal("the link is too long for a QR code".to_owned()))?;
    let page = CodePage {
        layout: layout(state, current, mode).await?,
        code: link,
        qr,
        expires,
        back,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

/// The form of `POST /profile/devices`; `action` says what to do. Never logged.
#[derive(Default, Deserialize)]
pub(crate) struct HubForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    device: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    repeat: String,
    /// The current hub password, asked when the account has one.
    #[serde(default)]
    current: String,
    /// A pairing link from **Add a device**.
    #[serde(default)]
    link: String,
}

/// `POST /profile/devices` (form): `sync` (an admin's syncs every account of the
/// library); `here` (sign in to the hub on this computer with the hub password) or
/// `here_link` (with a pairing link); and while this computer is the person's device
/// `pair` (shows a pairing link and its QR code), `remove` (a device), `name` (the
/// address's name part), `password` (the hub password), `recovery` (a new recovery
/// code, shown once) and `leave` (this computer is no longer their device). Refusals
/// show the page again with the reason.
pub(crate) async fn save(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<HubForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let mode = SidebarMode::from_headers(&headers);
    let id = current.id();
    let library = hub_library(&state).await?;
    let account = hub_account(&state, id).await?;
    let admin = current.is_admin();
    let on_hub = account.as_ref().is_some_and(HubAccount::on_hub);
    let here = account
        .as_ref()
        .filter(|a| a.on_this_computer)
        .and_then(|a| a.device.clone().map(|d| (a.clone(), d)));
    let outcome = match (form.action.as_str(), library) {
        ("sync", Some(library)) => match account {
            Some(account) => {
                // The account list first: invites redeemed, accounts gone.
                let refreshed = {
                    let (state, library) = (state.clone(), library.clone());
                    blocking(move || crate::web::hub_sync::refresh_library(&state, &library))
                        .await?
                };
                if let Err(e) = refreshed {
                    tracing::info!(error = %e, "cannot read the hub's account list");
                }
                let account = hub_account(&state, id).await?.unwrap_or(account);
                // An admin syncs every account of the library, the own one last.
                if admin {
                    let others =
                        super::profiles::user(&state, |_, conn| Ok(store::accounts(conn)?)).await?;
                    for other in others.into_iter().filter(|a| a.profile != id && a.on_hub()) {
                        if let Err(e) =
                            crate::web::hub_sync::sync_account(&state, library.clone(), other)
                                .await?
                        {
                            tracing::info!(error = %e, "a member's sync failed");
                        }
                    }
                }
                let synced =
                    crate::web::hub_sync::sync_account(&state, library.clone(), account).await?;
                // One session (V3 Phase 45): the requests before the catalog, which
                // then names the publications just made.
                if admin {
                    crate::web::hub_sync::serve_requests(&state, &library).await?;
                    let (state, library) = (state.clone(), library.clone());
                    let uploaded =
                        blocking(move || crate::web::hub_sync::upload_catalog(&state, &library))
                            .await?;
                    if let Err(e) = uploaded {
                        tracing::info!(error = %e, "the catalog upload failed");
                    }
                }
                match synced {
                    Ok(_) => Outcome::Done("synced"),
                    Err(crate::hub_client::sync::SyncError::Client(e)) => {
                        Outcome::Refused(e.user_text())
                    }
                    Err(e) => return Err(AppError::Internal(e.to_string())),
                }
            }
            None => Outcome::Refused("This profile has no account on the hub.".to_owned()),
        },
        (action @ ("here" | "here_link"), Some(library)) if on_hub && here.is_none() => {
            let account = account.clone().expect("checked");
            if account.hub_owner {
                Outcome::Refused(
                    "This computer becomes your device with the next sync: press Sync now."
                        .to_owned(),
                )
            } else {
                sign_in_here(&state, &library, account, action, &form).await?
            }
        }
        ("pair", Some(library)) if here.is_some() => {
            let (account, (_, token)) = here.expect("checked");
            let client = state.hub_client(&library.hub_url);
            let current_password = form.current.clone();
            let made = blocking(move || {
                let opened =
                    super::hub_here::open_current(&client, &token, &account, &current_password)?;
                client
                    .create_pairing_as(&token, opened.login_key.as_ref(), &opened.slots)
                    .map_err(|e| e.user_text())
            })
            .await?;
            match made {
                Ok(pairing) => {
                    tracing::info!(profile = id.0, "hub pairing link shown");
                    let link = library.hub_url.pair_link(&pairing);
                    return pair_page(
                        &state,
                        &current,
                        mode,
                        link,
                        Some(date_time(pairing.expires_at)),
                        state.urls().profile_devices(),
                    )
                    .await;
                }
                Err(text) => Outcome::Refused(text),
            }
        }
        ("remove", Some(library)) if here.is_some() => {
            let (account, (own, token)) = here.expect("checked");
            let device: i64 = form
                .device
                .trim()
                .parse()
                .map_err(|_| AppError::BadRequest("invalid device".to_owned()))?;
            let client = state.hub_client(&library.hub_url);
            let current_password = form.current.clone();
            let removed = blocking(move || {
                let login_key = if device == own {
                    None
                } else {
                    super::hub_here::open_current(&client, &token, &account, &current_password)?
                        .login_key
                };
                client
                    .remove_device(&token, device, login_key.as_ref())
                    .map_err(|e| e.user_text())
            })
            .await?;
            match removed {
                Ok(()) if device == own => {
                    leave_here(&state, id, "removed from the list of devices").await?;
                    Outcome::Done("left")
                }
                Ok(()) => {
                    tracing::info!(profile = id.0, device, "hub device removed");
                    Outcome::Done("removed")
                }
                Err(text) => Outcome::Refused(text),
            }
        }
        ("name", Some(library)) if here.is_some() => {
            let (account, (_, token)) = here.expect("checked");
            let Some(name) = read_label(&form.name) else {
                return refused(&state, &current, mode, NAME_RULES.to_owned()).await;
            };
            let client = state.hub_client(&library.hub_url);
            let (sent, current_password) = (name.clone(), form.current.clone());
            let changed = blocking(move || {
                let opened =
                    super::hub_here::open_current(&client, &token, &account, &current_password)?;
                client
                    .set_name(&token, opened.login_key.as_ref(), &sent)
                    .map_err(|e| e.user_text())
            })
            .await?;
            match changed {
                Ok(()) => {
                    super::profiles::user(&state, move |_, conn| {
                        Ok(store::set_name(conn, id, &name)?)
                    })
                    .await?;
                    tracing::info!(profile = id.0, "hub account name changed");
                    Outcome::Done("renamed")
                }
                Err(text) => Outcome::Refused(text),
            }
        }
        ("password", Some(library)) if here.is_some() => {
            let (account, (_, token)) = here.expect("checked");
            if let Err(text) = super::hub_here::check_new(&form.password, &form.repeat) {
                return refused(&state, &current, mode, text).await;
            }
            let client = state.hub_client(&library.hub_url);
            let (current_password, new) = (form.current.clone(), form.password.clone());
            match blocking(move || {
                super::hub_here::set_password(&client, &token, &account, &current_password, &new)
            })
            .await?
            {
                Ok(()) => {
                    tracing::info!(profile = id.0, "hub password set");
                    Outcome::Done("password")
                }
                Err(text) => Outcome::Refused(text),
            }
        }
        ("recovery", Some(library)) if here.is_some() => {
            let (account, (_, token)) = here.expect("checked");
            let client = state.hub_client(&library.hub_url);
            let current_password = form.current.clone();
            match blocking(move || {
                super::hub_here::new_recovery_code(&client, &token, &account, &current_password)
            })
            .await?
            {
                Ok(code) => {
                    tracing::info!(profile = id.0, "a new personal recovery code was made");
                    return page_response(
                        &state,
                        &current,
                        mode,
                        Some(
                            "Your new recovery code: keep it now, it is shown only this once. \
                             The old one, if any, no longer opens anything."
                                .to_owned(),
                        ),
                        None,
                        StatusCode::OK,
                        Some(code.grouped()),
                    )
                    .await;
                }
                Err(text) => Outcome::Refused(text),
            }
        }
        ("leave", Some(library)) if account.as_ref().is_some_and(|a| a.on_this_computer) => {
            if let Some((_, (own, token))) = here {
                // The hub forgets this device; one already refused needs nothing more.
                let removed = call(&state, library.hub_url.clone(), move |c| {
                    c.remove_device(&token, own, None)
                })
                .await?;
                match removed {
                    Ok(()) => {}
                    Err(e) if e.is_unauthorized() => {}
                    Err(e) => return refused(&state, &current, mode, e.user_text()).await,
                }
            }
            leave_here(&state, id, "").await?;
            Outcome::Done("left")
        }
        (
            "sync" | "here" | "here_link" | "pair" | "remove" | "name" | "password" | "recovery"
            | "leave",
            None,
        ) => Outcome::Refused("The library is not on the hub yet.".to_owned()),
        (
            "here" | "here_link" | "pair" | "remove" | "name" | "password" | "recovery" | "leave",
            Some(_),
        ) => {
            return Err(AppError::Forbidden);
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    match outcome {
        Outcome::Done(done) => Ok(Redirect::to(&format!(
            "{}?done={done}",
            state.urls().profile_devices()
        ))
        .into_response()),
        Outcome::Refused(error) => refused(&state, &current, mode, error).await,
    }
}

/// Signs the person in on this computer (`here`: with their hub password; `here_link`:
/// with a pairing link) and keeps the device and their personal key.
async fn sign_in_here(
    state: &AppState,
    library: &HubLibrary,
    account: HubAccount,
    action: &str,
    form: &HubForm,
) -> Result<Outcome, AppError> {
    let client = state.hub_client(&library.hub_url);
    let label = crate::hub_client::sync::device_label(&device_name(state));
    let (lib, profile) = (library.clone(), account.profile);
    let (by_link, password, link) = (
        action == "here_link",
        form.password.clone(),
        form.link.clone(),
    );
    let signed = blocking(move || {
        if by_link {
            super::hub_here::pair(&client, &account, &link, &label)
        } else {
            super::hub_here::sign_in(&client, &lib, &account, &password, &label)
                .map(|(device, personal)| (device, Some(personal)))
        }
    })
    .await?;
    match signed {
        Ok((device, personal)) => {
            super::profiles::user(state, move |_, conn| {
                store::set_here(conn, profile, &device, personal.as_ref())?;
                Ok(admin_log::record(
                    conn,
                    Some(profile),
                    admin_log::Act::DeviceHereOn,
                    "",
                    crate::annotations::now(),
                )?)
            })
            .await?;
            tracing::info!(
                profile = profile.0,
                "this computer is a device of the account"
            );
            Ok(Outcome::Done("here"))
        }
        Err(text) => Ok(Outcome::Refused(text)),
    }
}

/// Ends "this computer is my device" for `profile` here and logs it.
async fn leave_here(
    state: &AppState,
    profile: ProfileId,
    detail: &'static str,
) -> Result<(), AppError> {
    super::profiles::user(state, move |_, conn| {
        store::clear_here(conn, profile)?;
        Ok(admin_log::record(
            conn,
            Some(profile),
            admin_log::Act::DeviceHereOff,
            detail,
            crate::annotations::now(),
        )?)
    })
    .await?;
    tracing::info!(
        profile = profile.0,
        "this computer is no longer a device of the account"
    );
    Ok(())
}

async fn refused(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    error: String,
) -> Result<Response, AppError> {
    page_response(
        state,
        current,
        mode,
        None,
        Some(error),
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
    )
    .await
}

/// What a post did.
pub(crate) enum Outcome {
    /// Done: `303` to the page with this `done` value.
    Done(&'static str),
    /// Refused: the page again with this reason.
    Refused(String),
}

/// The rules of a name or handle, for refusals.
pub(crate) const NAME_RULES: &str = "Use 3 to 32 characters: Latin letters, digits, dashes \
     and underscores, starting and ending with a letter or digit.";

pub(crate) fn random_error(e: getrandom::Error) -> AppError {
    AppError::Internal(format!("no random numbers: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub_client::{HubInfo, major_minor};

    #[test]
    fn labels_are_suggested_within_the_format() {
        assert_eq!(suggest_label("Home library", "x"), "home-library");
        assert_eq!(suggest_label("  Книги  ", "library"), "library");
        assert_eq!(suggest_label("Smith's books!", "x"), "smith-s-books");
        assert_eq!(suggest_label("ab", "admin"), "admin");
        assert_eq!(suggest_label(&"x".repeat(40), "y").len(), 32);
    }

    #[test]
    fn an_older_hub_is_refused_by_its_version() {
        let info = |version: &str| HubInfo {
            service: "shelfgauge-hub".into(),
            version: version.into(),
            formats: crate::publication::format::SUPPORTED_VERSIONS,
            registration: "open".into(),
            limits: crate::hub_client::HubLimits {
                max_blob_bytes: 1,
                max_record_bytes: 1,
                max_sync_records: 1,
                publication_expiry_days: 0,
                unused_library_days: None,
            },
            passwords: None,
            operator: None,
            catalog_formats: None,
            quotas: None,
            wait_max: None,
            protocol: Some(crate::hub::PROTOCOLS),
            notice: None,
            lending: None,
            mail: None,
        };
        // One minor version below this build.
        let (major, minor) = major_minor(crate::VERSION).unwrap();
        let older = if minor > 0 {
            format!("{major}.{}.3", minor - 1)
        } else {
            format!("{}.9.0", major - 1)
        };
        let refusal = version_refusal(&info(&older)).unwrap();
        assert!(
            refusal.contains(&format!("runs shelfgauge {older}")),
            "{refusal}"
        );
        assert_eq!(version_refusal(&info(crate::VERSION)), None);
        assert_eq!(version_refusal(&info("9.0.0")), None);
        // The protocol decides first: a V2 hub names none.
        let v2 = HubInfo {
            protocol: None,
            ..info(crate::VERSION)
        };
        assert!(version_refusal(&v2).unwrap().contains("older version"));
        let range = |min, max| HubInfo {
            protocol: Some(crate::publication::format::VersionRange { min, max }),
            ..info("9.0.0")
        };
        let p = crate::hub::PROTOCOL;
        assert!(
            version_refusal(&range(p - 1, p - 1))
                .unwrap()
                .contains("upgrade it")
        );
        assert!(
            version_refusal(&range(p + 1, p + 2))
                .unwrap()
                .contains("update shelfgauge")
        );
        assert_eq!(version_refusal(&range(p - 1, p + 1)), None);
    }
}
