//! My profile → Phone and devices: this profile's account on the library's hub
//! (Phase 30; the library-wide part moved to Settings → Hub in V3 Phase 44.1,
//! [`super::hub_settings`]), and the helpers both pages share.
//!
//! The owner profile pairs its phone, sees and removes its devices, changes the name
//! part of its address and sets an optional hub password (derived on this computer,
//! [`shelfgauge_core::password`]). Any profile with an account sees its address and
//! the last sync, and syncs now. Before the library is on a hub an admin gets the way
//! to Settings → Hub.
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
use crate::hub::address::normalize_label;
use crate::hub_client::keys::{self, AccountKey};
use crate::hub_client::store::{self, HubAccount, HubLibrary, Role};
use crate::hub_client::{ClientError, HubClient, HubInfo, HubUrl, PasswordUpload};
use crate::profiles::ProfileId;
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
    owner: bool,
    has_password: bool,
    /// A pending invite: "invited until <date>" or "password reset until <date>".
    pending: Option<String>,
    gone: bool,
    synced: Option<String>,
    sync_error: Option<String>,
}

/// A device of the owner account as the page shows it.
struct DeviceView {
    id: i64,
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

/// `(major, minor)` of a version text `MAJOR.MINOR.PATCH[+BUILD]`.
fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split(['.', '+', '-']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The refusal of a hub older than this library (its API is another), if it is.
pub(crate) fn version_refusal(info: &HubInfo) -> Option<String> {
    let base = crate::VERSION.split('+').next().unwrap_or(crate::VERSION);
    match info.protocol {
        None => {
            return Some(format!(
                "This hub runs shelfgauge {}, an older version without the network of \
                 libraries; the library needs a hub of {base} or newer. Ask the hub’s operator \
                 to upgrade it.",
                info.version
            ));
        }
        Some(range) if range.max < crate::hub::PROTOCOL => {
            return Some(format!(
                "This hub runs shelfgauge {}; the library needs {base} or newer. Ask the \
                 hub’s operator to upgrade it.",
                info.version
            ));
        }
        Some(range) if range.min > crate::hub::PROTOCOL => {
            return Some(format!(
                "This hub runs shelfgauge {}, which no longer works with this library \
                 ({base}): update shelfgauge on this computer.",
                info.version
            ));
        }
        Some(_) => {}
    }
    let ours = major_minor(crate::VERSION)?;
    let theirs = major_minor(&info.version)?;
    (theirs < ours).then(|| {
        let base = crate::VERSION.split('+').next().unwrap_or(crate::VERSION);
        format!(
            "This hub runs shelfgauge {}; the library needs {base} or newer. Ask the hub’s \
             operator to upgrade it.",
            info.version
        )
    })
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

fn pending_text(account: &HubAccount) -> Option<String> {
    let invite = account.invite.as_ref()?;
    Some(match invite.kind {
        store::InviteKind::New => format!("Invited, until {}", date(invite.expires_at)),
        store::InviteKind::Reset => {
            format!("Password reset sent, until {}", date(invite.expires_at))
        }
    })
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
    let library = hub_library(state).await?;
    let account = hub_account(state, current.id()).await?;
    let configured = configured_hub(state);
    let admin = current.is_admin();
    let mut error = error;
    if library.is_none() && admin {
        error = error.or(super::hub_settings::removed_text(state).await?);
    }
    let mut devices = Vec::new();
    let mut devices_error = None;
    let mut has_password = false;
    match &library {
        Some(library) if account.as_ref().is_some_and(|a| a.role == Role::Owner) => {
            let (url, token) = (library.hub_url.clone(), library.token.clone());
            let key = account.as_ref().map(|a| a.key.clone()).expect("checked");
            let listed = call(state, url, move |c| {
                let devices = c.owner_devices(&token)?;
                let members = c.members(&token)?;
                Ok((devices, members))
            })
            .await?;
            match listed {
                Ok((list, members)) => {
                    has_password = members.iter().any(|m| m.owner && m.has_password);
                    devices = list
                        .into_iter()
                        .map(|d| DeviceView {
                            id: d.id,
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
                Err(e) => devices_error = Some(e.user_text()),
            }
        }
        _ => {}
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
            owner: a.role == Role::Owner,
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
    )
    .await
}

/// The pairing link of the owner's phone with its QR code.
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
}

/// `POST /profile/devices` (form): `sync` (an admin's syncs every account of the
/// library), and for the owner profile `pair` (shows a pairing link and its QR code),
/// `remove` (a device), `name` (the address's name part), `password` (the hub
/// password). Refusals show the page again with the reason.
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
    let owner = account.as_ref().is_some_and(|a| a.role == Role::Owner);
    let admin = current.is_admin();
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
        ("pair", Some(_))
            if owner
                && super::profiles::user(&state, |_, conn| {
                    Ok(crate::hub_client::vault::owner_key_missing(conn)?)
                })
                .await? =>
        {
            Outcome::Refused(OWNER_KEY_MISSING.to_owned())
        }
        ("pair", Some(library)) if owner => {
            let key = account.as_ref().map(|a| a.key.clone()).expect("checked");
            let slots = owner_slots(&state, &key).await?;
            let token = library.token.clone();
            match call(&state, library.hub_url.clone(), move |c| {
                c.create_pairing(&token, &slots)
            })
            .await?
            {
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
                Err(e) => Outcome::Refused(e.user_text()),
            }
        }
        ("remove", Some(library)) if owner => {
            let device: i64 = form
                .device
                .trim()
                .parse()
                .map_err(|_| AppError::BadRequest("invalid device".to_owned()))?;
            let token = library.token.clone();
            match call(&state, library.hub_url.clone(), move |c| {
                c.remove_owner_device(&token, device)
            })
            .await?
            {
                Ok(()) => {
                    tracing::info!(profile = id.0, device, "hub device removed");
                    Outcome::Done("removed")
                }
                Err(e) => Outcome::Refused(e.user_text()),
            }
        }
        ("name", Some(library)) if owner => {
            let Some(name) = normalize_label(&form.name) else {
                return refused(&state, &current, mode, NAME_RULES.to_owned()).await;
            };
            let token = library.token.clone();
            let sent = name.clone();
            match call(&state, library.hub_url.clone(), move |c| {
                c.set_owner_name(&token, &sent)
            })
            .await?
            {
                Ok(()) => {
                    super::profiles::user(&state, move |_, conn| {
                        Ok(store::set_name(conn, id, &name)?)
                    })
                    .await?;
                    tracing::info!(profile = id.0, "hub owner name changed");
                    Outcome::Done("renamed")
                }
                Err(e) => Outcome::Refused(e.user_text()),
            }
        }
        ("password", Some(library)) if owner => {
            let key = account.as_ref().map(|a| a.key.clone()).expect("checked");
            let fresh = keys::PersonalKey::generate().map_err(random_error)?;
            let (personal, missing) = super::profiles::user(&state, move |_, conn| {
                Ok((
                    store::owner_personal_key(conn, &fresh)?,
                    crate::hub_client::vault::owner_key_missing(conn)?,
                ))
            })
            .await?;
            if missing {
                // The bundle on the hub holds the owner's personal key: a password set
                // now would seal one without it (V3 Phase 48.1).
                Outcome::Refused(OWNER_KEY_MISSING.to_owned())
            } else {
                set_owner_password(&library, &key, personal, &form.password, &form.repeat).await?
            }
        }
        ("sync" | "pair" | "remove" | "name" | "password", None) => {
            Outcome::Refused("The library is not on the hub yet.".to_owned())
        }
        ("pair" | "remove" | "name" | "password", Some(_)) => {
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

/// Why the owner's password cannot change in a restored library before the owner's
/// notes are back.
pub(crate) const OWNER_KEY_MISSING: &str = "This library was restored from its recovery code \
     and does not hold your notes yet: bring them back on Settings → Hub (with your own \
     recovery code) before you set a password or pair a device here.";

/// The rules of a name or handle, for refusals.
pub(crate) const NAME_RULES: &str = "Use 3 to 32 characters: Latin letters, digits, dashes \
     and underscores, starting and ending with a letter or digit.";

pub(crate) fn random_error(e: getrandom::Error) -> AppError {
    AppError::Internal(format!("no random numbers: {e}"))
}

/// The owner's key slots for a pairing: the account key `key` and the owner's
/// personal key (made now if the library has none yet).
/// Refused while a restored library waits for the owner's key (V3 Phase 48.1): a
/// device paired then would never get it.
pub(crate) async fn owner_slots(
    state: &AppState,
    key: &AccountKey,
) -> Result<shelfgauge_core::keys::KeySlots, AppError> {
    let fresh = keys::PersonalKey::generate().map_err(random_error)?;
    let (personal, missing) = super::profiles::user(state, move |_, conn| {
        Ok((
            store::owner_personal_key(conn, &fresh)?,
            crate::hub_client::vault::owner_key_missing(conn)?,
        ))
    })
    .await?;
    if missing {
        return Err(AppError::BadRequest(OWNER_KEY_MISSING.to_owned()));
    }
    Ok(keys::slots(key, personal.as_ref()))
}

/// Sets the owner account's hub password: derived here with the hub's parameters
/// (never weaker than the built-in minimum), the key slots (the account key and the
/// owner's personal key) sealed under the wrapping key; the library never keeps the
/// password.
async fn set_owner_password(
    library: &HubLibrary,
    key: &AccountKey,
    personal: Option<keys::PersonalKey>,
    password: &str,
    repeat: &str,
) -> Result<Outcome, AppError> {
    use shelfgauge_core::password;
    if password.chars().count() < password::MIN_PASSWORD_CHARS {
        return Ok(Outcome::Refused(format!(
            "Use at least {} characters; a few words are easy to remember.",
            password::MIN_PASSWORD_CHARS
        )));
    }
    if password != repeat {
        return Ok(Outcome::Refused("The two passwords differ.".to_owned()));
    }
    let url = library.hub_url.clone();
    let info = match blocking(move || HubClient::new(url).info()).await? {
        Ok(info) => info,
        Err(e) => return Ok(Outcome::Refused(e.user_text())),
    };
    let (memory_kib, iterations) =
        info.passwords
            .map_or((password::MIN_MEMORY_KIB, password::MIN_ITERATIONS), |p| {
                (
                    p.memory_kib.max(password::MIN_MEMORY_KIB),
                    p.iterations.max(password::MIN_ITERATIONS),
                )
            });
    let mut salt = [0u8; password::SALT_LEN];
    getrandom::fill(&mut salt).map_err(random_error)?;
    let password = password.to_owned();
    let key = key.clone();
    let (url, token) = (library.hub_url.clone(), library.token.clone());
    let result = blocking(move || {
        let keys = password::derive(&password, &salt, memory_kib, iterations)
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let slots = keys::slots(&key, personal.as_ref());
        let generations: Vec<u32> = personal.iter().map(|p| p.key_id).collect();
        let bundle = keys::seal_slots(
            &AccountKey::new(keys.wrapping_key),
            keys::BUNDLE_KIND,
            &slots,
        )
        .map_err(random_error)?;
        let upload = PasswordUpload {
            login_key: &keys.login_key,
            salt: &salt,
            memory_kib,
            iterations,
            bundle: &bundle,
            generations: &generations,
        };
        Ok::<_, AppError>(HubClient::new(url).set_owner_password(&token, &upload))
    })
    .await??;
    match result {
        Ok(()) => {
            tracing::info!("hub owner password set");
            Ok(Outcome::Done("password"))
        }
        Err(e) => Ok(Outcome::Refused(e.user_text())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
