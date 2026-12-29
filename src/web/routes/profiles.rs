//! Profiles in the browser: the picker and the PIN page, My profile, the theme and
//! reader settings, and the admin's profile management (Settings → Profiles).
//!
//! The picker routes need no profile (they are where one is chosen); they sit behind
//! the Host and Origin checks, but outside the auth slot: requests from other devices
//! are sent to the login ([`super::login`]) instead, before any PIN is tried, since a
//! PIN is never accepted from another device. Every choice starts a new session with
//! a new token (no session fixation); a PIN set, change or removal ends the profile's
//! other sessions and renews the current token, a password set, change or removal
//! ends its other password sessions. PINs, passwords, names and tokens are never
//! logged, only profile ids.

use std::time::Instant;

use askama::Template;
use axum::Json;
use axum::extract::rejection::{FormRejection, JsonRejection, QueryRejection};
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use rusqlite::Connection;
use serde::Deserialize;

use super::annotations::ApiError;
use super::server_settings::{LAST_ADMIN_PASSWORD, password_login};
use super::{parse_id, render};
use crate::annotations::attach;
use crate::annotations::now;
use crate::hub_client::store::{HubAccount, InviteKind};
use crate::profiles::admin_log;
use crate::profiles::password;
use crate::profiles::pin::{self, Failure};
use crate::profiles::session::{self, Level, Token};
use crate::profiles::store::{self, ProfileError};
use crate::profiles::{COLOR_NAMES, COLORS, Profile, ProfileId, ProfileSettings, Role};
use crate::web::hub_state;
use crate::web::layout::{Layout, SidebarMode};
use crate::web::profile::{
    CurrentProfile, Keep, clear_cookie, cookie_tokens, local_path, set_cookie,
};
use crate::web::security::Peer;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState, Urls};

/// The `next` parameter of the picker routes.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Next {
    next: Option<String>,
}

impl Next {
    pub(crate) fn from(query: Result<Query<Next>, QueryRejection>) -> Self {
        query.map(|Query(next)| next).unwrap_or_default()
    }

    /// The local page to go to (the home page if missing or not local).
    pub(crate) fn path(&self, urls: &Urls) -> String {
        local_path(urls, self.next.as_deref())
    }
}

/// A profile as a tile or a row.
pub(crate) struct ProfileView {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) initials: String,
    pub(crate) color: u8,
    pub(crate) admin: bool,
    pub(crate) has_pin: bool,
    pub(crate) has_password: bool,
    /// "2026-10-19" or "never".
    pub(crate) last_seen: String,
    /// The profile's account on the hub, when the library is there (admin's list).
    pub(crate) hub: Option<super::members::HubStatus>,
    /// Made by a hub invite.
    pub(crate) hub_only: bool,
    /// Holds the only admin password while logins with passwords are on: it stays.
    pub(crate) last_admin_password: bool,
    /// The profile of the admin who looks (Settings → Profiles): what is on My profile
    /// is not offered there too.
    pub(crate) you: bool,
}

impl ProfileView {
    /// Whether the admin deleted the profile's hub account and the hub deletes it later.
    pub(crate) fn hub_deleting(&self) -> bool {
        self.hub.as_ref().is_some_and(|h| h.deleting)
    }

    pub(crate) fn new(profile: &Profile) -> Self {
        Self {
            id: profile.id.0,
            name: profile.name.clone(),
            initials: profile.initials(),
            color: profile.color,
            admin: profile.is_admin(),
            has_pin: profile.has_pin,
            has_password: profile.has_password,
            last_seen: profile
                .last_seen_at
                .map_or_else(|| "never".to_owned(), super::date),
            hub: None,
            hub_only: profile.hub_only,
            last_admin_password: false,
            you: false,
        }
    }
}

/// A color choice of a form.
pub(crate) struct ColorChoice {
    pub(crate) index: u8,
    pub(crate) name: &'static str,
    pub(crate) checked: bool,
}

/// The color choices with `selected` checked.
pub(crate) fn colors(selected: u8) -> Vec<ColorChoice> {
    (0..COLORS)
        .map(|index| ColorChoice {
            index,
            name: COLOR_NAMES[usize::from(index)],
            checked: index == selected,
        })
        .collect()
}

#[derive(Template)]
#[template(path = "profiles.html")]
struct PickerPage {
    layout: Layout,
    profiles: Vec<ProfileView>,
    next: String,
}

/// `GET /profiles`: the picker. With a single profile there is nothing to choose: back
/// to `next`. From another device: the login.
pub(crate) async fn picker(
    State(state): State<AppState>,
    peer: Peer,
    query: Result<Query<Next>, QueryRejection>,
) -> Result<Response, AppError> {
    let next = Next::from(query).path(state.urls());
    if peer.is_remote() {
        return Ok(Redirect::to(&state.urls().login(Some(&next))).into_response());
    }
    let profiles = user(&state, |_, conn| Ok(store::list_local(conn)?)).await?;
    if profiles.len() <= 1 {
        return Ok(Redirect::to(&next).into_response());
    }
    let page = PickerPage {
        layout: Layout::without_profile(&state, "Who is reading?"),
        profiles: profiles.iter().map(ProfileView::new).collect(),
        next,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

/// Runs `f` with the locked user-data connection on a blocking thread.
pub(crate) async fn user<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&AppState, &Connection) -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    let state = state.clone();
    crate::web::blocking(move || f(&state, &state.userdata().lock())).await?
}

/// The form of `POST /profiles/{id}/select`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct SelectForm {
    #[serde(default)]
    next: String,
}

/// `POST /profiles/{id}/select`: a profile without a PIN starts a session (cookie,
/// `303` to `next`); one with a PIN goes to its PIN page. From another device: the
/// profile's password form.
pub(crate) async fn select(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Path(id): Path<String>,
    form: Result<Form<SelectForm>, FormRejection>,
) -> Result<Response, AppError> {
    let id = ProfileId(parse_id(&id)?);
    let next = local_path(state.urls(), form.ok().map(|Form(f)| f.next).as_deref());
    if peer.is_remote() {
        return Ok(Redirect::to(&state.urls().login_profile(id.0, Some(&next))).into_response());
    }
    let profile = user(&state, move |_, conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or(AppError::NotFound)?;
    if profile.has_pin {
        let url = format!(
            "{}?next={}",
            state.urls().profile_action(id.0, "pin"),
            percent_encoding::utf8_percent_encode(&next, percent_encoding::NON_ALPHANUMERIC)
        );
        return Ok(Redirect::to(&url).into_response());
    }
    start_session(&state, &headers, id, &next).await
}

/// Starts a local session of `profile` (ending the sessions in the request's cookies)
/// and redirects to `next` with the cookie.
async fn start_session(
    state: &AppState,
    headers: &HeaderMap,
    profile: ProfileId,
    next: &str,
) -> Result<Response, AppError> {
    let token = new_session(state, headers, profile, Level::Local, false).await?;
    tracing::info!(profile = profile.0, "profile selected");
    Ok((
        [(
            header::SET_COOKIE,
            set_cookie(state, headers, &token, Keep::Remember),
        )],
        Redirect::to(next),
    )
        .into_response())
}

/// Ends the sessions in the request's cookies and starts a new one of `profile`.
pub(crate) async fn new_session(
    state: &AppState,
    headers: &HeaderMap,
    profile: ProfileId,
    level: Level,
    remote: bool,
) -> Result<Token, AppError> {
    let old = cookie_tokens(headers);
    user(state, move |_, conn| {
        for token in &old {
            session::end(conn, token)?;
        }
        Ok(session::create(conn, profile, level, remote, now())?)
    })
    .await
}

#[derive(Template)]
#[template(path = "profile_pin.html")]
struct PinPage {
    layout: Layout,
    profile: ProfileView,
    action: String,
    next: String,
    /// The error under the field.
    error: Option<String>,
    /// Locked: the field is disabled.
    locked: bool,
}

/// "30 seconds", "2 minutes".
pub(crate) fn wait_text(wait: std::time::Duration) -> String {
    let seconds = wait.as_secs().max(1);
    if seconds < 90 {
        super::figures::count(seconds, "second", "seconds")
    } else {
        super::figures::count(seconds.div_ceil(60), "minute", "minutes")
    }
}

fn locked_text(wait: std::time::Duration) -> String {
    format!("Too many wrong PINs. Try again in {}.", wait_text(wait))
}

/// `GET /profiles/{id}/pin`: the PIN form of a profile. From another device: the
/// profile's password form.
pub(crate) async fn pin_page(
    State(state): State<AppState>,
    peer: Peer,
    Path(id): Path<String>,
    query: Result<Query<Next>, QueryRejection>,
) -> Result<Response, AppError> {
    let id = ProfileId(parse_id(&id)?);
    let next = Next::from(query).path(state.urls());
    if peer.is_remote() {
        return Ok(Redirect::to(&state.urls().login_profile(id.0, Some(&next))).into_response());
    }
    let profile = user(&state, move |_, conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or(AppError::NotFound)?;
    let wait = state.pins().locked(id, Instant::now());
    let page = pin_view(
        &state,
        &profile,
        next,
        wait.map(locked_text),
        wait.is_some(),
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

fn pin_view(
    state: &AppState,
    profile: &Profile,
    next: String,
    error: Option<String>,
    locked: bool,
) -> PinPage {
    PinPage {
        layout: Layout::without_profile(state, "Enter the PIN"),
        action: state.urls().profile_action(profile.id.0, "pin"),
        profile: ProfileView::new(profile),
        next,
        error,
        locked,
    }
}

/// The form of `POST /profiles/{id}/pin`. The PIN is never logged.
#[derive(Default, Deserialize)]
pub(crate) struct PinForm {
    #[serde(default)]
    pin: String,
    #[serde(default)]
    next: String,
}

/// What checking a PIN gave.
enum Checked {
    Ok,
    Wrong(Failure),
    Locked(std::time::Duration),
}

/// Checks `entered` against the PIN of `profile` with the lockout: the try is counted
/// first (so parallel requests get no more guesses, and a locked profile costs no
/// hashing; malformed PINs count too), the hash is read under the user-data lock and
/// verified after it is released, one argon2 run at a time.
async fn check_pin(
    state: &AppState,
    profile: ProfileId,
    entered: String,
) -> Result<Checked, AppError> {
    let wrong = match state.pins().begin(profile, Instant::now()) {
        Ok(wrong) => wrong,
        Err(wait) => return Ok(Checked::Locked(wait)),
    };
    let hash = user(state, move |_, conn| Ok(store::pin_hash(conn, profile)?)).await?;
    let s = state.clone();
    let ok = crate::web::blocking(move || match hash {
        Some(hash) => {
            let _one = s.pins().hashing();
            pin::check_format(&entered).is_ok() && pin::verify(&entered, &hash)
        }
        None => true,
    })
    .await?;
    if ok {
        state.pins().success(profile);
        return Ok(Checked::Ok);
    }
    match wrong {
        Failure::TriesLeft(left) => {
            tracing::info!(profile = profile.0, tries_left = left, "pin rejected");
        }
        Failure::Locked(wait) => {
            tracing::warn!(profile = profile.0, seconds = wait.as_secs(), "pin locked");
        }
    }
    Ok(Checked::Wrong(wrong))
}

/// Hashes a new PIN on a blocking thread, one argon2 run at a time.
async fn hash_pin(state: &AppState, pin: String) -> Result<String, AppError> {
    let s = state.clone();
    crate::web::blocking(move || {
        let _one = s.pins().hashing();
        pin::hash(&pin)
    })
    .await?
    .map_err(|e| AppError::Internal(e.to_string()))
}

/// The message and status of a wrong PIN.
fn wrong_pin(failure: Failure) -> (StatusCode, String, bool) {
    match failure {
        Failure::TriesLeft(left) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "Wrong PIN. {} left.",
                super::figures::count(left.into(), "try", "tries")
            ),
            false,
        ),
        Failure::Locked(wait) => (StatusCode::TOO_MANY_REQUESTS, locked_text(wait), true),
    }
}

/// `POST /profiles/{id}/pin`: checks the PIN; right: a session (cookie, `303` to
/// `next`); wrong: `422` with the tries left; locked: `429` with the wait. From another
/// device the PIN is not even tried (it would count against the person at the
/// computer): the profile's password form.
pub(crate) async fn pin(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Path(id): Path<String>,
    form: Result<Form<PinForm>, FormRejection>,
) -> Result<Response, AppError> {
    let id = ProfileId(parse_id(&id)?);
    let form = form.map(|Form(f)| f).unwrap_or_default();
    let next = local_path(state.urls(), Some(&form.next));
    if peer.is_remote() {
        return Ok(Redirect::to(&state.urls().login_profile(id.0, Some(&next))).into_response());
    }
    let profile = user(&state, move |_, conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or(AppError::NotFound)?;
    let (status, error, locked) = match check_pin(&state, id, form.pin).await? {
        Checked::Ok => return start_session(&state, &headers, id, &next).await,
        Checked::Locked(wait) => (StatusCode::TOO_MANY_REQUESTS, locked_text(wait), true),
        Checked::Wrong(failure) => wrong_pin(failure),
    };
    let page = pin_view(&state, &profile, next, Some(error), locked);
    Ok((status, render(&page)?).into_response())
}

/// `POST /profiles/leave` and `POST /logout`: ends the session (row and cookie) and
/// goes to the picker, or from another device to the login.
pub(crate) async fn leave(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let tokens = cookie_tokens(&headers);
    user(&state, move |_, conn| {
        for token in &tokens {
            session::end(conn, token)?;
        }
        Ok(())
    })
    .await?;
    let to = if peer.is_remote() {
        state.urls().login(None)
    } else {
        state.urls().profiles(None)
    };
    Ok((
        [(header::SET_COOKIE, clear_cookie(&state))],
        Redirect::to(&to),
    )
        .into_response())
}

/// `POST /profile/settings` (JSON): replaces the profile's theme and reader settings
/// (only known names with allowed values are kept); `204`.
pub(crate) async fn save_settings(
    State(state): State<AppState>,
    current: CurrentProfile,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(value) = body?;
    let settings = ProfileSettings::from_json(&value);
    let id = current.id();
    user(&state, move |_, conn| {
        store::save_settings(conn, id, &settings).map_err(profile_error)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn profile_error(e: ProfileError) -> AppError {
    match e {
        ProfileError::NotFound => AppError::NotFound,
        ProfileError::Storage(e) => e.into(),
        e => AppError::BadRequest(e.to_string()),
    }
}

// ---------- My profile ----------

/// A theme choice.
pub(crate) struct ThemeChoice {
    pub(crate) value: &'static str,
    pub(crate) label: &'static str,
    pub(crate) selected: bool,
}

const THEMES: &[(&str, &str)] = &[
    ("", "Auto"),
    ("light", "Light"),
    ("sepia", "Sepia"),
    ("mist", "Mist"),
    ("sage", "Sage"),
    ("dark", "Dark"),
    ("navy", "Navy"),
    ("forest", "Forest"),
    ("wine", "Wine"),
    ("custom", "Custom"),
];

/// The background and the accent of each built-in theme (`assets/style.css`; a test
/// keeps them equal): what My profile's Custom colors start from before Custom has its
/// own. Auto and Custom start from Light's.
const THEME_COLORS: &[(&str, &str, &str)] = &[
    ("light", "#ffffff", "#0969da"),
    ("sepia", "#f6efe2", "#8a4b14"),
    ("mist", "#e6e7e3", "#0a5cb8"),
    ("sage", "#dde8d8", "#1d6b52"),
    ("dark", "#0d1117", "#4493f8"),
    ("navy", "#161f30", "#82aaff"),
    ("forest", "#15261d", "#8ccf9f"),
    ("wine", "#2a171b", "#f4a6b8"),
];

/// The choices of Auto's day (`tlight`) or night (`tdark`) theme, the saved one
/// selected (the default when none is).
fn auto_choices(settings: &ProfileSettings, name: &str) -> Vec<ThemeChoice> {
    let (_, allowed) = crate::profiles::SETTINGS
        .iter()
        .find(|(n, _)| *n == name)
        .expect("tlight and tdark are settings");
    let chosen = settings.get(name).unwrap_or(allowed[0]);
    allowed
        .iter()
        .map(|value| ThemeChoice {
            value,
            label: THEMES
                .iter()
                .find(|(v, _)| v == value)
                .map_or(*value, |(_, label)| *label),
            selected: *value == chosen,
        })
        .collect()
}

/// Custom's background and accent for My profile's color fields: its own, or those
/// of the theme chosen.
fn custom_colors(settings: &ProfileSettings) -> (String, String) {
    let theme = settings.get("theme").unwrap_or("light");
    let (_, bg, accent) = THEME_COLORS
        .iter()
        .find(|(t, _, _)| *t == theme)
        .unwrap_or(&THEME_COLORS[0]);
    (
        settings.color("cbg").unwrap_or(bg).to_owned(),
        settings.color("caccent").unwrap_or(accent).to_owned(),
    )
}

/// The name of a reader font (a value of the `font` setting) as the panel shows it.
fn font_label(value: &str) -> &str {
    match value {
        "literata" => "Literata",
        "pt-serif" => "PT Serif",
        "merriweather" => "Merriweather",
        "lora" => "Lora",
        "inter" => "Inter",
        "jetbrains-mono" => "JetBrains Mono",
        _ => value,
    }
}

/// The line spacing of each step of the `leading` setting (reader.css).
const LEADINGS: [&str; 8] = ["1.2", "1.3", "1.4", "1.5", "1.65", "1.75", "1.9", "2"];

/// The column width of each step of the `width` setting (reader.css: rem × 16).
const WIDTHS: [&str; 8] = [
    "448px", "512px", "576px", "640px", "736px", "832px", "960px", "full",
];

/// The label of step `value` (`"0"`–`"7"`) of a setting with steps.
fn step_label(value: &str, labels: &[&'static str; 8]) -> Option<&'static str> {
    value
        .parse::<usize>()
        .ok()
        .and_then(|i| labels.get(i).copied())
}

/// The reader settings that differ from the defaults, e.g. "serif font, text size 19px".
fn reader_summary(settings: &ProfileSettings) -> String {
    let parts: Vec<String> = settings
        .iter()
        .filter_map(|(name, value)| match name {
            "font" => Some(format!("{} font", font_label(value))),
            // Step 0 is 14px, a pixel a step (`assets/reader.css`).
            "size" => value
                .parse::<u32>()
                .ok()
                .map(|step| format!("text size {}px", 14 + step)),
            "leading" => step_label(value, &LEADINGS).map(|l| format!("line spacing {l}")),
            "width" => step_label(value, &WIDTHS).map(|w| {
                if w == "full" {
                    "full text width".to_owned()
                } else {
                    format!("text width {w}")
                }
            }),
            "align" => Some(
                if value == "justify" {
                    "justified"
                } else {
                    "left-aligned"
                }
                .to_owned(),
            ),
            "status" => Some(format!("status line {value}")),
            "awake" => Some(if value == "off" {
                "screen not kept on".to_owned()
            } else {
                format!("screen kept on for {value} min")
            }),
            "turn" => Some(if value == "fade" {
                "page turns fading".to_owned()
            } else {
                "page turns without the shutter".to_owned()
            }),
            "highlight" => Some(if value == "off" {
                "no line highlight".to_owned()
            } else {
                format!("line highlight for {value} s")
            }),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        "default".to_owned()
    } else {
        parts.join(", ")
    }
}

#[derive(Template)]
#[template(path = "profile.html")]
struct MyProfilePage {
    layout: Layout,
    profile: ProfileView,
    several: bool,
    share: bool,
    colors: Vec<ColorChoice>,
    themes: Vec<ThemeChoice>,
    /// The chosen theme's name.
    theme_label: &'static str,
    /// Auto's day and night themes.
    day_themes: Vec<ThemeChoice>,
    night_themes: Vec<ThemeChoice>,
    /// Custom's background and accent (`#rrggbb`) for the color fields.
    custom_bg: String,
    custom_accent: String,
    reader_summary: String,
    reader_default: bool,
    /// Whether the request comes from another device (the password cannot be removed
    /// from there).
    remote: bool,
    /// Whether `[server] auth = "password"` (the password is used).
    auth: bool,
    /// The notice at the top (what was just done).
    notice: Option<String>,
    /// Field errors: `(field, message)`.
    errors: Vec<(&'static str, String)>,
    /// The folded row just used: it is open (V3 Phase 56.5).
    section: Option<&'static str>,
    /// Whether the hub password and the recovery code can be changed here.
    hub: HubSecrets,
    /// A recovery code just made, shown once.
    code: Option<String>,
    min_hub_password: usize,
    /// The submitted name (after an error) or the profile's.
    name: String,
    action: String,
    leave_action: String,
    logout_action: String,
    devices_action: String,
    profiles_action: String,
    server_action: String,
}

/// The hub password and the recovery code on My profile, as far as this library knows
/// without asking the hub: the page opens also when the hub does not answer.
struct HubSecrets {
    /// The state on the row's line.
    state: &'static str,
    /// Why they cannot be changed here now; `None`: they can.
    reason: Option<&'static str>,
}

impl HubSecrets {
    fn new(on_a_hub: bool, account: Option<&HubAccount>) -> Self {
        let (state, reason) = match account {
            _ if !on_a_hub => ("no hub", Some("This library is not on a hub yet.")),
            None => (
                "no account",
                Some("You have no account on the hub yet: an admin invites you."),
            ),
            Some(a) if a.gone_at.is_some() => (
                "no account",
                Some("Your account is no longer on the hub: an admin can invite you again."),
            ),
            Some(a) if a.on_this_computer && a.device.is_some() => ("signed in here", None),
            Some(a) if a.hub_owner => (
                "not signed in here",
                Some("This computer becomes one of your devices with the next sync."),
            ),
            Some(a) if !a.on_hub() => (
                "invited",
                Some("You choose it when you open your invite link."),
            ),
            Some(_) => (
                "not signed in here",
                Some(
                    "You are not signed in to the hub on this computer. Change it in the hub \
                     reader, under My account, or sign in here first.",
                ),
            ),
        };
        Self { state, reason }
    }
}

impl MyProfilePage {
    fn error(&self, field: &str) -> Option<&str> {
        self.errors
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, m)| m.as_str())
    }

    /// Whether the folded row `id` is open when the page is shown: the one just used,
    /// and one with an error.
    fn is_open(&self, id: &str) -> bool {
        self.section == Some(id)
            || (self.errors.iter()).any(|(field, _)| match id {
                "password" => field.ends_with("_password"),
                "pin" => field.ends_with("_pin"),
                _ => *field == id,
            })
    }
}

/// The folded row of My profile a `?done=` value belongs to.
fn section_of_done(done: &str) -> Option<&'static str> {
    Some(match done {
        "theme" => "theme",
        "reading" => "reading",
        "hub-password" => "hub-password",
        "password-set" | "password-removed" => "password",
        "pin-set" | "pin-removed" => "pin",
        "signed-out" => "browsers",
        _ => return None,
    })
}

/// The query of `GET /profile`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ProfileDone {
    done: Option<String>,
}

fn done_text(done: Option<&str>) -> Option<String> {
    Some(
        match done? {
            "saved" => "Your profile was saved.",
            "theme" => "The theme was saved.",
            "hub-password" => "Your hub password is set: sign in with it in the hub reader.",
            "pin-set" => "Your PIN was saved. Your other browsers were signed out.",
            "pin-removed" => "Your PIN was removed. Your other browsers were signed out.",
            "reading" => "The reading settings are back to their defaults.",
            "signed-out" => "Your other browsers were signed out.",
            "password-set" => {
                "Your library password was saved. Your other browsers that logged in with it were \
                 signed out."
            }
            "password-removed" => {
                "Your library password was removed: this profile can be used only on the computer \
                 with the library."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// What My profile shows besides the profile: what was just done or refused.
#[derive(Default)]
pub(super) struct Shown {
    pub(super) notice: Option<String>,
    /// Field errors: `(field, message)`.
    pub(super) errors: Vec<(&'static str, String)>,
    /// The submitted name (after an error).
    pub(super) name: Option<String>,
    /// The folded row to open.
    pub(super) section: Option<&'static str>,
    /// A recovery code just made.
    pub(super) code: Option<String>,
}

/// My profile with `shown`, answered with `status`.
pub(super) async fn my_profile_response(
    state: &AppState,
    current: &CurrentProfile,
    mode: SidebarMode,
    status: StatusCode,
    shown: Shown,
) -> Result<Response, AppError> {
    let (s, current) = (state.clone(), current.clone());
    let page = state
        .db(move |conn| my_profile_page(&s, &current, conn, mode, shown))
        .await?;
    Ok((
        status,
        [(header::CACHE_CONTROL, "no-store")],
        render(&page)?,
    )
        .into_response())
}

fn my_profile_page(
    state: &AppState,
    current: &CurrentProfile,
    conn: &Connection,
    mode: SidebarMode,
    shown: Shown,
) -> Result<MyProfilePage, AppError> {
    let profile = &current.profile;
    let settings = profile.settings.clone().unwrap_or_default();
    let theme = settings.get("theme").unwrap_or("");
    let summary = reader_summary(&settings);
    let urls = state.urls();
    let mut view = ProfileView::new(profile);
    let hub = {
        let user = state.userdata().lock();
        view.last_admin_password =
            password_login(state) && store::holds_last_admin_password(&user, profile.id)?;
        HubSecrets::new(
            crate::hub_client::store::library(&user)?.is_some(),
            crate::hub_client::store::account(&user, profile.id)?.as_ref(),
        )
    };
    Ok(MyProfilePage {
        layout: Layout::new(
            state,
            current,
            "My profile",
            sidebar::build(conn, state, mode, &Focus::None)?,
        ),
        profile: view,
        several: current.several(),
        share: profile.share_activity,
        colors: colors(profile.color),
        themes: THEMES
            .iter()
            .map(|(value, label)| ThemeChoice {
                value,
                label,
                selected: *value == theme,
            })
            .collect(),
        theme_label: (THEMES.iter())
            .find(|(value, _)| *value == theme)
            .map_or("", |(_, label)| *label),
        day_themes: auto_choices(&settings, "tlight"),
        night_themes: auto_choices(&settings, "tdark"),
        custom_bg: custom_colors(&settings).0,
        custom_accent: custom_colors(&settings).1,
        reader_default: summary == "default",
        reader_summary: summary,
        remote: current.remote,
        auth: state.auth().is_configured(),
        notice: shown.notice,
        errors: shown.errors,
        section: shown.section,
        hub,
        code: shown.code,
        min_hub_password: shelfgauge_core::password::MIN_PASSWORD_CHARS,
        name: shown.name.unwrap_or_else(|| profile.name.clone()),
        action: urls.my_profile(),
        leave_action: urls.leave_profile(),
        logout_action: urls.logout(),
        devices_action: urls.profile_devices(),
        profiles_action: urls.manage_profiles(),
        server_action: urls.settings_action("server"),
    })
}

/// `GET /profile`: My profile.
pub(crate) async fn my_profile(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<ProfileDone>, QueryRejection>,
) -> Result<Response, AppError> {
    let done = query.map(|Query(d)| d).unwrap_or_default();
    let mode = SidebarMode::from_headers(&headers);
    let shown = Shown {
        notice: done_text(done.done.as_deref()),
        section: done.done.as_deref().and_then(section_of_done),
        ..Shown::default()
    };
    my_profile_response(&state, &current, mode, StatusCode::OK, shown).await
}

/// The form of `POST /profile`; `action` says which part. PINs are never logged.
#[derive(Default, Deserialize)]
pub(crate) struct MyProfileForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    name: String,
    color: Option<String>,
    share: Option<String>,
    theme: Option<String>,
    tlight: Option<String>,
    tdark: Option<String>,
    cbg: Option<String>,
    caccent: Option<String>,
    #[serde(default)]
    current_pin: String,
    #[serde(default)]
    new_pin: String,
    #[serde(default)]
    confirm_pin: String,
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    new_password: String,
    #[serde(default)]
    confirm_password: String,
}

/// What a My profile post did.
enum Saved {
    /// Done: `303` to the page with this `done` value, with a renewed cookie.
    Done(&'static str, Option<Token>),
    /// Refused: the page again with these field errors.
    Refused(StatusCode, Vec<(&'static str, String)>),
}

/// `POST /profile` (form): saves the name, color and sharing (`action=details`) or the
/// theme with its choices (`theme`), sets, changes or removes the PIN (`set-pin`, `remove-pin`; the
/// current PIN is needed when there is one) or the password (`set-password`,
/// `remove-password`; the current password is needed when there is one, and it cannot
/// be removed from another device), resets the reading settings (`reset-reading`) or
/// ends the other sessions (`sign-out-others`).
/// Post/redirect/get; `422` with field errors.
pub(crate) async fn save_my_profile(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<MyProfileForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let id = current.id();
    let saved = match form.action.as_str() {
        "details" => save_details(&state, &current, &form).await?,
        "theme" => save_theme(&state, &current, &form).await?,
        // A PIN is never checked from another device: its tries would count against
        // the person at the computer.
        "set-pin" | "remove-pin" if current.remote => Saved::Refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![(
                "new_pin",
                "The PIN can be changed only on the computer with the library.".to_owned(),
            )],
        ),
        // With one profile nobody is asked: a PIN would promise a lock that is not
        // there. One left from before can be removed.
        "set-pin" if !current.several() => Saved::Refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![(
                "new_pin",
                "A PIN can be set once there is a second profile.".to_owned(),
            )],
        ),
        "set-pin" | "remove-pin" => save_pin(&state, &current, &form).await?,
        "set-password" | "remove-password" => save_password(&state, &current, &form).await?,
        "reset-reading" => {
            // The theme and the Custom theme's colors stay.
            let settings = current
                .profile
                .settings
                .as_ref()
                .map(ProfileSettings::kept_on_reset)
                .unwrap_or_default();
            user(&state, move |_, conn| {
                store::save_settings(conn, id, &settings).map_err(profile_error)
            })
            .await?;
            Saved::Done("reading", None)
        }
        "sign-out-others" => {
            let keep = current.token.clone();
            user(&state, move |_, conn| {
                Ok(session::end_others(conn, id, keep.as_ref())?)
            })
            .await?;
            Saved::Done("signed-out", None)
        }
        _ => return Err(AppError::BadRequest("unknown action".to_owned())),
    };
    match saved {
        Saved::Done(done, token) => {
            let url = format!("{}?done={done}", state.urls().my_profile());
            match token {
                Some(token) => Ok((
                    [(
                        header::SET_COOKIE,
                        set_cookie(&state, &headers, &token, Keep::Remember),
                    )],
                    Redirect::to(&url),
                )
                    .into_response()),
                None => Ok(Redirect::to(&url).into_response()),
            }
        }
        Saved::Refused(status, errors) => {
            let mode = SidebarMode::from_headers(&headers);
            let shown = Shown {
                errors,
                // Only the form of the name sends one; the others show the profile's.
                name: (form.action == "details").then(|| form.name.clone()),
                ..Shown::default()
            };
            my_profile_response(&state, &current, mode, status, shown).await
        }
    }
}

/// The color index of a form value.
fn parse_color(value: Option<&str>) -> Option<u8> {
    value
        .and_then(|v| v.trim().parse::<u8>().ok())
        .filter(|c| *c < COLORS)
}

async fn save_details(
    state: &AppState,
    current: &CurrentProfile,
    form: &MyProfileForm,
) -> Result<Saved, AppError> {
    let id = current.id();
    let old_name = current.profile.name.clone();
    let name = form.name.clone();
    let color = parse_color(form.color.as_deref());
    let share = form.share.is_some();
    let several = current.several();
    let result = user(state, move |state, conn| {
        let mut errors = Vec::new();
        let new_name = match store::rename(conn, id, &name) {
            Ok(new_name) => Some(new_name),
            Err(e @ (ProfileError::InvalidName(_) | ProfileError::DuplicateName)) => {
                errors.push(("name", e.to_string()));
                None
            }
            Err(e) => return Err(profile_error(e)),
        };
        if errors.is_empty() {
            if let Some(color) = color {
                store::set_color(conn, id, color).map_err(profile_error)?;
            }
            if several {
                store::set_sharing(conn, id, share).map_err(profile_error)?;
            }
            if let Some(new_name) = &new_name {
                state.exporter().rename_profile(id, &old_name, new_name);
            }
        }
        Ok(errors)
    })
    .await?;
    Ok(if result.is_empty() {
        Saved::Done("saved", None)
    } else {
        Saved::Refused(StatusCode::UNPROCESSABLE_ENTITY, result)
    })
}

/// Saves the theme, Auto's day and night themes and Custom's colors.
async fn save_theme(
    state: &AppState,
    current: &CurrentProfile,
    form: &MyProfileForm,
) -> Result<Saved, AppError> {
    let id = current.id();
    let settings = current.profile.settings.clone().unwrap_or_default();
    let mut value = serde_json::Map::new();
    for (k, v) in settings.iter() {
        value.insert(k.to_owned(), v.into());
    }
    value.insert(
        "theme".to_owned(),
        form.theme.as_deref().unwrap_or_default().into(),
    );
    // Auto's day and night themes (a default drops the saved one).
    for (name, chosen) in [("tlight", &form.tlight), ("tdark", &form.tdark)] {
        if let Some(chosen) = chosen {
            value.insert(name.to_owned(), chosen.as_str().into());
        }
    }
    // A color field always sends a color, touched or not: kept only with Custom,
    // so another theme leaves the panel's first Custom to copy the theme shown.
    if form.theme.as_deref() == Some("custom") {
        for (name, color) in [("cbg", &form.cbg), ("caccent", &form.caccent)] {
            if let Some(color) = color {
                value.insert(name.to_owned(), color.as_str().into());
            }
        }
    }
    let settings = ProfileSettings::from_json(&serde_json::Value::Object(value));
    user(state, move |_, conn| {
        store::save_settings(conn, id, &settings).map_err(profile_error)
    })
    .await?;
    Ok(Saved::Done("theme", None))
}

async fn save_pin(
    state: &AppState,
    current: &CurrentProfile,
    form: &MyProfileForm,
) -> Result<Saved, AppError> {
    let id = current.id();
    let remove = form.action == "remove-pin";
    if current.profile.has_pin {
        match check_pin(state, id, form.current_pin.clone()).await? {
            Checked::Ok => {}
            Checked::Locked(wait) => {
                return Ok(Saved::Refused(
                    StatusCode::TOO_MANY_REQUESTS,
                    vec![("current_pin", locked_text(wait))],
                ));
            }
            Checked::Wrong(failure) => {
                let (status, message, _) = wrong_pin(failure);
                return Ok(Saved::Refused(status, vec![("current_pin", message)]));
            }
        }
    } else if remove {
        return Ok(Saved::Done("pin-removed", None));
    }
    let hash = if remove {
        None
    } else {
        if pin::check_format(&form.new_pin).is_err() {
            return Ok(Saved::Refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                vec![("new_pin", "A PIN has 4 to 8 digits.".to_owned())],
            ));
        }
        if form.new_pin != form.confirm_pin {
            return Ok(Saved::Refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                vec![("confirm_pin", "The two PINs differ.".to_owned())],
            ));
        }
        Some(hash_pin(state, form.new_pin.clone()).await?)
    };
    let token = current.token.clone();
    let renewed = user(state, move |_, conn| {
        store::set_pin_hash(conn, id, hash.as_deref()).map_err(profile_error)?;
        session::end_others(conn, id, token.as_ref())?;
        Ok(match &token {
            Some(token) => session::renew(conn, token, now())?,
            None => None,
        })
    })
    .await?;
    state.pins().success(id);
    tracing::info!(profile = id.0, removed = remove, "pin changed");
    Ok(Saved::Done(
        if remove { "pin-removed" } else { "pin-set" },
        renewed,
    ))
}

/// What checking a password gave (the message of a wrong one, for the form).
pub(crate) enum CheckedPassword {
    Ok,
    Wrong(StatusCode, String),
}

/// The message and status of a wrong password.
pub(crate) fn wrong_password(failure: Failure) -> (StatusCode, String) {
    match failure {
        Failure::TriesLeft(left) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "Wrong password. {} left.",
                super::figures::count(left.into(), "try", "tries")
            ),
        ),
        Failure::Locked(wait) => (StatusCode::TOO_MANY_REQUESTS, password_locked_text(wait)),
    }
}

pub(crate) fn password_locked_text(wait: std::time::Duration) -> String {
    format!(
        "Too many wrong passwords. Try again in {}.",
        wait_text(wait)
    )
}

/// Checks `entered` against the password of `profile` with the profile's lockout, as
/// [`check_pin`] does: the try is counted first, the hash read under the user-data
/// lock and verified after it is released, one argon2 run at a time. A profile
/// without a password never matches.
pub(crate) async fn check_password(
    state: &AppState,
    profile: ProfileId,
    entered: String,
) -> Result<CheckedPassword, AppError> {
    let wrong = match state.passwords().begin(profile, Instant::now()) {
        Ok(wrong) => wrong,
        Err(wait) => {
            return Ok(CheckedPassword::Wrong(
                StatusCode::TOO_MANY_REQUESTS,
                password_locked_text(wait),
            ));
        }
    };
    let hash = user(state, move |_, conn| {
        Ok(store::password_hash(conn, profile)?)
    })
    .await?;
    let s = state.clone();
    let ok = crate::web::blocking(move || match hash {
        Some(hash) => {
            let _one = s.pins().hashing();
            password::verify(&entered, &hash)
        }
        None => false,
    })
    .await?;
    if ok {
        state.passwords().success(profile);
        return Ok(CheckedPassword::Ok);
    }
    match wrong {
        Failure::TriesLeft(left) => {
            tracing::info!(profile = profile.0, tries_left = left, "password rejected");
        }
        Failure::Locked(wait) => {
            tracing::warn!(
                profile = profile.0,
                seconds = wait.as_secs(),
                "password locked"
            );
        }
    }
    let (status, message) = wrong_password(wrong);
    Ok(CheckedPassword::Wrong(status, message))
}

async fn save_password(
    state: &AppState,
    current: &CurrentProfile,
    form: &MyProfileForm,
) -> Result<Saved, AppError> {
    let id = current.id();
    let remove = form.action == "remove-password";
    if remove && current.remote {
        return Ok(Saved::Refused(
            StatusCode::UNPROCESSABLE_ENTITY,
            vec![(
                "current_password",
                "The library password can be removed only on the computer with the library."
                    .to_owned(),
            )],
        ));
    }
    if remove && password_login(state) {
        let last = user(state, move |_, conn| {
            Ok(store::holds_last_admin_password(conn, id)?)
        })
        .await?;
        if last {
            return Ok(Saved::Refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                vec![("current_password", LAST_ADMIN_PASSWORD.to_owned())],
            ));
        }
    }
    if current.profile.has_password {
        if let CheckedPassword::Wrong(status, message) =
            check_password(state, id, form.current_password.clone()).await?
        {
            return Ok(Saved::Refused(status, vec![("current_password", message)]));
        }
    } else if remove {
        return Ok(Saved::Done("password-removed", None));
    }
    let hash = if remove {
        None
    } else {
        if let Err(e) = password::check_format(&form.new_password) {
            let message = match e {
                password::PasswordError::TooLong => "A password has at most 128 characters.",
                _ => "A password has at least 10 characters.",
            };
            return Ok(Saved::Refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                vec![("new_password", message.to_owned())],
            ));
        }
        if form.new_password != form.confirm_password {
            return Ok(Saved::Refused(
                StatusCode::UNPROCESSABLE_ENTITY,
                vec![("confirm_password", "The two passwords differ.".to_owned())],
            ));
        }
        Some(hash_password(state, form.new_password.clone()).await?)
    };
    // The session of this request stays (a password session from another device, or
    // a local one); the other devices log in again.
    let keep = current.token.clone();
    user(state, move |_, conn| {
        store::set_password_hash(conn, id, hash.as_deref(), now()).map_err(profile_error)?;
        session::end_password_sessions(conn, id, keep.as_ref())?;
        Ok(())
    })
    .await?;
    state.passwords().success(id);
    tracing::info!(profile = id.0, removed = remove, "password changed");
    Ok(Saved::Done(
        if remove {
            "password-removed"
        } else {
            "password-set"
        },
        None,
    ))
}

/// Hashes a new password on a blocking thread, one argon2 run at a time.
async fn hash_password(state: &AppState, entered: String) -> Result<String, AppError> {
    let s = state.clone();
    crate::web::blocking(move || {
        let _one = s.pins().hashing();
        password::hash(&entered)
    })
    .await?
    .map_err(|e| AppError::Internal(e.to_string()))
}

// ---------- Settings → Profiles (admin) ----------

/// The list and forms of Settings → Profiles.
pub(crate) struct ProfilesSection {
    /// The profiles of this computer (also those with an account on the hub).
    pub(crate) local: Vec<ProfileView>,
    /// The people who read only through the hub (`hub_only`).
    pub(crate) through_hub: Vec<ProfileView>,
    pub(crate) colors: Vec<ColorChoice>,
    pub(crate) can_add: bool,
    pub(crate) add_action: String,
    /// Whether `[server] auth = "password"` (passwords are shown).
    pub(crate) auth: bool,
    /// The notice of the last action, if any.
    pub(crate) notice: Option<(&'static str, String)>,
    /// Whether the library is on the hub (members can be invited).
    pub(crate) hub: bool,
}

impl ProfilesSection {
    /// The list with the notice for the page's `profile` query value.
    pub(crate) fn load(
        state: &AppState,
        current: ProfileId,
        done: Option<&str>,
    ) -> Result<Self, AppError> {
        let (profiles, library, accounts) = {
            let conn = state.userdata().lock();
            (
                store::list(&conn)?,
                crate::hub_client::store::library(&conn)?,
                crate::hub_client::store::accounts(&conn)?,
            )
        };
        let notice = done.and_then(|done| {
            Some(match done {
                "hub-missing" => (
                    "error",
                    "Put the library on the hub first: Settings → Hub.".to_owned(),
                ),
                "hub-has-account" => (
                    "error",
                    "This profile has an account on the hub already: Reset hub password \
                     gives them a new password."
                        .to_owned(),
                ),
                "hub-no-account" => (
                    "error",
                    "This profile has no account on the hub: invite them first.".to_owned(),
                ),
                "hub-refused" => (
                    "error",
                    "The hub refused or cannot be reached; try again later.".to_owned(),
                ),
                "signed-out" => (
                    "ok",
                    "Every device of the account was signed out; the person signs in again \
                     with their password."
                        .to_owned(),
                ),
                "added" => ("ok", "The profile was added.".to_owned()),
                "renamed" => ("ok", "The profile was renamed.".to_owned()),
                "color" => ("ok", "The color was changed.".to_owned()),
                "role" => ("ok", "The role was changed.".to_owned()),
                "pin-removed" => (
                    "ok",
                    "The PIN was removed; the profile's browsers were signed out.".to_owned(),
                ),
                "password-removed" => (
                    "ok",
                    "The library password was removed; the profile's other browsers were signed out."
                        .to_owned(),
                ),
                "deleted" if library.is_some() => (
                    "ok",
                    "The profile was deleted, with its account on the hub. If this person may \
                     have kept a copy of the library key, change the library key (Settings → \
                     Hub)."
                        .to_owned(),
                ),
                "deleted" => ("ok", "The profile was deleted.".to_owned()),
                "deletion-scheduled" => (
                    "ok",
                    "The hub deletes this person's account after a delay: until then it is \
                     read only, so they can sign in and export their notes. The profile goes \
                     with it; Cancel deletion keeps both."
                        .to_owned(),
                ),
                "deletion-cancelled" => (
                    "ok",
                    "The deletion was cancelled: the account and the profile stay.".to_owned(),
                ),
                "duplicate" => ("error", "Another profile already has this name.".to_owned()),
                "name" => (
                    "error",
                    "A name has 1 to 32 characters and no control characters.".to_owned(),
                ),
                "too-many" => (
                    "error",
                    format!(
                        "There can be at most {} profiles.",
                        crate::profiles::MAX_PROFILES
                    ),
                ),
                "pin" => ("error", "A PIN has 4 to 8 digits.".to_owned()),
                "last-admin" => (
                    "error",
                    "This is the last admin: make another profile an admin first (or \
                     `shelfgauge profiles add NAME --admin` on the computer)."
                        .to_owned(),
                ),
                "own-secret" => (
                    "error",
                    "Your own PIN and library password are changed on My profile.".to_owned(),
                ),
                "last-admin-password" => ("error", LAST_ADMIN_PASSWORD.to_owned()),
                "hub-role" => (
                    "error",
                    "Someone who reads only through the hub has no role on this computer."
                        .to_owned(),
                ),
                _ => return None,
            })
        });
        // The only admin with a password keeps it, its role and its profile.
        let holders: Vec<ProfileId> = profiles
            .iter()
            .filter(|p| p.is_admin() && p.has_password)
            .map(|p| p.id)
            .collect();
        let last = match holders[..] {
            [id] if password_login(state) => Some(id),
            _ => None,
        };
        let can_add = profiles.len() < crate::profiles::MAX_PROFILES;
        let (through_hub, local) = profiles
            .iter()
            .map(|p| {
                let mut view = ProfileView::new(p);
                view.last_admin_password = last == Some(p.id);
                view.you = p.id == current;
                view.hub = library.as_ref().map(|l| {
                    super::members::status(accounts.iter().find(|a| a.profile == p.id), l)
                });
                view
            })
            .partition(|view| view.hub_only);
        Ok(Self {
            can_add,
            local,
            through_hub,
            hub: library.is_some(),
            colors: colors(0),
            add_action: state.urls().manage_profiles(),
            auth: state.auth().is_configured(),
            notice,
        })
    }
}

/// Settings → Profiles: the profiles of this computer with Add a profile, then the
/// people who read only through the hub with Invite someone.
#[derive(Template)]
#[template(path = "settings_profiles.html")]
struct ProfilesPage {
    layout: Layout,
    profiles: ProfilesSection,
    settings_action: String,
    /// How many people a new library may invite a day, and until when.
    invites_hint: Option<String>,
}

/// The hint about the invites of a library that is new on its hub, by the hub's last
/// answer (V3 Phase 56.11); none where the number stays the same afterwards.
async fn invites_hint(state: &AppState) -> Result<Option<String>, AppError> {
    let Some(library) = super::dashboard_hub::used_library(state).await? else {
        return Ok(None);
    };
    hub_state::ask_if_old(state, &library);
    let kept = state.kept_hub(&library);
    Ok(kept.new_until().and_then(|(on_hub, until)| {
        let (limits, after) = (on_hub.limits?, on_hub.limits_after?);
        (limits.invites_per_day > 0 && limits.invites_per_day != after.invites_per_day).then(|| {
            format!(
                "The library is new on its hub: until {} it may invite {} a day.",
                super::date(until),
                super::figures::count(
                    u64::from(limits.invites_per_day),
                    "new person",
                    "new people"
                )
            )
        })
    }))
}

/// The query of `GET /settings/profiles`: what was just done.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ProfilesDone {
    /// The code of the last action (see [`ProfilesSection::load`]).
    profile: Option<String>,
}

/// `GET /settings/profiles` (admin): Settings → Profiles.
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    query: Result<Query<ProfilesDone>, QueryRejection>,
) -> Result<Response, AppError> {
    let done = query.map(|Query(done)| done).unwrap_or_default();
    let mode = SidebarMode::from_headers(&headers);
    let invites_hint = invites_hint(&state).await?;
    let s = state.clone();
    let page = state
        .db(move |conn| {
            Ok(ProfilesPage {
                invites_hint,
                layout: Layout::new(
                    &s,
                    &current,
                    "Profiles",
                    sidebar::build(conn, &s, mode, &Focus::None)?,
                ),
                profiles: ProfilesSection::load(&s, current.id(), done.profile.as_deref())?,
                settings_action: s.urls().settings(),
            })
        })
        .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

/// The address of Settings → Profiles with the code `done` of the last action.
pub(crate) fn profiles_done(urls: &Urls, done: &str) -> String {
    format!("{}?profile={done}", urls.manage_profiles())
}

/// Back to Settings → Profiles with `done`.
fn back_to_profiles(urls: &Urls, done: &str) -> Redirect {
    Redirect::to(&profiles_done(urls, done))
}

/// The code of a refused change for Settings → Profiles.
fn refused(e: ProfileError) -> Result<&'static str, AppError> {
    Ok(match e {
        ProfileError::InvalidName(_) => "name",
        ProfileError::DuplicateName => "duplicate",
        ProfileError::TooMany => "too-many",
        ProfileError::LastAdmin => "last-admin",
        ProfileError::InvalidColor => return Err(AppError::BadRequest("unknown color".into())),
        ProfileError::NotFound => return Err(AppError::NotFound),
        ProfileError::Storage(e) => return Err(e.into()),
    })
}

/// The form of `POST /settings/profiles`. The PIN is never logged.
#[derive(Default, Deserialize)]
pub(crate) struct AddForm {
    #[serde(default)]
    name: String,
    color: Option<String>,
    role: Option<String>,
    #[serde(default)]
    pin: String,
    /// `1`: **Invite someone**: the profile is made for reading through the hub
    /// (`hub_only`, a reader) and the invite link is shown at once.
    #[serde(default)]
    hub_invite: String,
}

/// The name an invite offers the person: none for a profile still called after the
/// day of its invite ([`invited_profile`]), so they appear by their address.
fn given_name(profile_name: &str) -> String {
    let placeholder = profile_name.strip_prefix("Invited ").is_some_and(|rest| {
        let day = rest.split(" (").next().unwrap_or(rest);
        day.len() == 10 && day.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    });
    if placeholder {
        String::new()
    } else {
        profile_name.to_owned()
    }
}

/// A profile for an invite given without a name: `Invited <date>` (with a number when
/// that is taken), in the colour fewest profiles have.
fn invited_profile(
    conn: &rusqlite::Connection,
    role: Role,
    now: i64,
) -> Result<crate::profiles::Profile, store::ProfileError> {
    let profiles = store::list(conn).map_err(store::ProfileError::from)?;
    let color = (0..crate::profiles::COLORS)
        .min_by_key(|c| profiles.iter().filter(|p| p.color == *c).count())
        .unwrap_or(0);
    let day = super::date(now);
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("Invited {day}")
        } else {
            format!("Invited {day} ({n})")
        };
        match store::create(conn, &name, color, role, now) {
            Err(store::ProfileError::DuplicateName) if n < crate::profiles::MAX_PROFILES => {
                n += 1;
            }
            other => return other,
        }
    }
}

/// `POST /settings/profiles` (admin): adds a profile (with an optional PIN); with
/// `hub_invite` a reader made for the hub, then its invite page. Adding the second
/// profile also starts an owner session in this browser, so the admin is not sent to
/// the picker.
pub(crate) async fn add(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    form: Result<Form<AddForm>, FormRejection>,
) -> Result<Response, AppError> {
    let Form(form) = form.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let urls = state.urls().clone();
    let pin = form.pin.trim().to_owned();
    if !pin.is_empty() && pin::check_format(&pin).is_err() {
        return Ok(back_to_profiles(&urls, "pin").into_response());
    }
    let hash = if pin.is_empty() {
        None
    } else {
        Some(hash_pin(&state, pin).await?)
    };
    let color = parse_color(form.color.as_deref()).unwrap_or(0);
    let hub_invite = form.hub_invite == "1";
    let role = match form.role.as_deref() {
        Some("admin") if !hub_invite => Role::Admin,
        _ => Role::Reader,
    };
    if hub_invite && super::hub::hub_library(&state).await?.is_none() {
        return Ok(back_to_profiles(&urls, "hub-missing").into_response());
    }
    let invited_name = form.name.trim().to_owned();
    // An invite without a name: the profile is called after the day of the invite
    // until the person's display name (their address name unless they choose one)
    // renames it.
    let unnamed = hub_invite && invited_name.is_empty();
    // From another device the admin already has a password session.
    let first_other = !current.several() && !current.remote && !hub_invite;
    let admin = current.id();
    let outcome = user(&state, move |_, conn| {
        let created = if unnamed {
            invited_profile(conn, role, now())
        } else {
            store::create(conn, &form.name, color, role, now())
        };
        let profile = match created {
            Ok(profile) => profile,
            Err(e) => return Ok(Err(refused(e)?)),
        };
        if let Some(hash) = &hash {
            store::set_pin_hash(conn, profile.id, Some(hash)).map_err(profile_error)?;
        }
        if hub_invite {
            store::set_hub_only(conn, profile.id, true)?;
        }
        tracing::info!(profile = profile.id.0, "profile added");
        // The admin keeps working without choosing a profile.
        let token = if first_other {
            Some(session::create(conn, admin, Level::Local, false, now())?)
        } else {
            None
        };
        Ok(Ok((token, profile.id)))
    })
    .await?;
    let outcome = outcome.map(|(token, id)| {
        if hub_invite {
            (token, Some(id))
        } else {
            (token, None)
        }
    });
    if let Ok((_, Some(id))) = &outcome {
        let page =
            super::members::invite(&state, &current, *id, invited_name, InviteKind::New).await?;
        let page = match page {
            Ok(page) => page,
            Err(refusal) => super::members::refused(&state, &refusal),
        };
        return Ok(match &outcome {
            Ok((Some(token), _)) => (
                [(
                    header::SET_COOKIE,
                    set_cookie(&state, &headers, token, Keep::Remember),
                )],
                page,
            )
                .into_response(),
            _ => page,
        });
    }
    let outcome = outcome.map(|(token, _)| token);
    match outcome {
        Err(code) => Ok(back_to_profiles(&urls, code).into_response()),
        Ok(Some(token)) => Ok((
            [(
                header::SET_COOKIE,
                set_cookie(&state, &headers, &token, Keep::Remember),
            )],
            back_to_profiles(&urls, "added"),
        )
            .into_response()),
        Ok(None) => Ok(back_to_profiles(&urls, "added").into_response()),
    }
}

/// The form of the admin's profile actions.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ManageForm {
    #[serde(default)]
    name: String,
    color: Option<String>,
    role: Option<String>,
}

/// `POST /settings/profiles/{id}/{action}` (admin): `rename`, `color`, `role`,
/// `remove-pin`, `remove-password` (ends the profile's password sessions), `export`
/// (the profile's Markdown export), `delete` (needs the profile's name typed in
/// `name`; its hub account is removed too), and for the hub `invite` (a first invite
/// or **Invite again**), `reset` (**Reset hub password**) and `sign-out` (**Sign out all
/// devices**); `invite` and `reset` answer with the link's page.
pub(crate) async fn manage(
    State(state): State<AppState>,
    current: CurrentProfile,
    Path((id, action)): Path<(String, String)>,
    form: Result<Form<ManageForm>, FormRejection>,
) -> Result<Response, AppError> {
    let id = ProfileId(parse_id(&id)?);
    let form = form.map(|Form(f)| f).unwrap_or_default();
    let urls = state.urls().clone();
    let profile = user(&state, move |_, conn| Ok(store::get(conn, id)?))
        .await?
        .ok_or(AppError::NotFound)?;
    // Removing the password, the role or the profile of the only admin with a password
    // is refused while logins with passwords are on (see `password_login`).
    let guard = password_login(&state);
    let last = move |conn: &Connection| -> Result<bool, AppError> {
        Ok(guard && store::holds_last_admin_password(conn, id)?)
    };
    let done: &'static str = match action.as_str() {
        "invite" | "reset" => {
            let kind = if action == "invite" {
                InviteKind::New
            } else {
                InviteKind::Reset
            };
            return Ok(
                match super::members::invite(&state, &current, id, given_name(&profile.name), kind)
                    .await?
                {
                    Ok(page) => page,
                    Err(refusal) => super::members::refused(&state, &refusal),
                },
            );
        }
        "sign-out" => match super::members::sign_out(&state, id).await? {
            Ok(_) => "signed-out",
            Err(refusal) => super::members::refusal_code(&refusal),
        },
        "keep" => match super::members::keep(&state, id).await? {
            Ok(()) => "deletion-cancelled",
            Err(refusal) => super::members::refusal_code(&refusal),
        },
        "rename" => {
            let old = profile.name.clone();
            let name = form.name.clone();
            user(&state, move |state, conn| {
                match store::rename(conn, id, &name) {
                    Ok(new) => {
                        state.exporter().rename_profile(id, &old, &new);
                        Ok("renamed")
                    }
                    Err(e) => refused(e),
                }
            })
            .await?
        }
        "color" => {
            let color = parse_color(form.color.as_deref())
                .ok_or_else(|| AppError::BadRequest("unknown color".into()))?;
            user(&state, move |_, conn| {
                store::set_color(conn, id, color).map_err(profile_error)?;
                Ok("color")
            })
            .await?
        }
        // A role opens admin pages of the library itself, which they never sign in to.
        "role" if profile.hub_only => "hub-role",
        "role" => {
            let role = form
                .role
                .as_deref()
                .and_then(Role::parse)
                .ok_or_else(|| AppError::BadRequest("unknown role".into()))?;
            let (by, name) = (current.id(), profile.name.clone());
            user(&state, move |_, conn| {
                if role != Role::Admin && last(conn)? {
                    return Ok("last-admin-password");
                }
                match store::set_role(conn, id, role) {
                    Ok(()) => {
                        admin_log::record(
                            conn,
                            Some(by),
                            admin_log::Act::Role,
                            &format!("{name}: {}", role.as_str()),
                            now(),
                        )?;
                        Ok("role")
                    }
                    Err(e) => refused(e),
                }
            })
            .await?
        }
        // The own secrets only on My profile, which asks for the current one.
        "remove-pin" | "remove-password" if id == current.id() => "own-secret",
        "remove-pin" => {
            user(&state, move |_, conn| {
                store::set_pin_hash(conn, id, None).map_err(profile_error)?;
                session::end_others(conn, id, None)?;
                Ok(())
            })
            .await?;
            state.pins().success(id);
            tracing::info!(profile = id.0, "pin removed by an admin");
            "pin-removed"
        }
        "remove-password" => {
            let removed = user(&state, move |_, conn| {
                if last(conn)? {
                    return Ok(false);
                }
                store::set_password_hash(conn, id, None, now()).map_err(profile_error)?;
                session::end_password_sessions(conn, id, None)?;
                Ok(true)
            })
            .await?;
            if removed {
                state.passwords().success(id);
                tracing::info!(profile = id.0, "password removed by an admin");
                "password-removed"
            } else {
                "last-admin-password"
            }
        }
        "export" => {
            let summary = state
                .user_db(move |state, index| {
                    Ok(attach::export_all(
                        index,
                        &state.userdata().lock(),
                        state.exporter(),
                        Some(id),
                    )?)
                })
                .await?;
            let url = format!(
                "{}?exported={}",
                urls.manage_profile(id.0, "delete"),
                summary.annotations
            );
            return Ok(Redirect::to(&url).into_response());
        }
        "delete" => {
            if user(&state, move |_, conn| Ok(store::is_last_admin(conn, id)?)).await? {
                "last-admin"
            } else if form.name.trim().to_lowercase() != profile.name.to_lowercase() {
                let url = format!("{}?mismatch=1", urls.manage_profile(id.0, "delete"));
                return Ok(Redirect::to(&url).into_response());
            } else if user(&state, move |_, conn| last(conn)).await? {
                "last-admin-password"
            } else if super::hub::hub_account(&state, id)
                .await?
                .is_some_and(|a| a.on_hub() && !a.hub_owner)
            {
                // A member on the hub: the hub keeps the account for the delay so the
                // person can export (V3 S5); the profile goes with it.
                match super::members::schedule_deletion(&state, id).await? {
                    Ok(Some(_)) => {
                        let (by, name) = (current.id(), profile.name.clone());
                        user(&state, move |_, conn| {
                            Ok(admin_log::record(
                                conn,
                                Some(by),
                                admin_log::Act::ProfileDeleted,
                                &format!("{name} (after the hub's delay)"),
                                now(),
                            )?)
                        })
                        .await?;
                        "deletion-scheduled"
                    }
                    Ok(None) => delete_now(&state, &current, id).await?,
                    Err(refusal) => super::members::refusal_code(&refusal),
                }
            } else {
                delete_now(&state, &current, id).await?
            }
        }
        _ => return Err(AppError::NotFound),
    };
    Ok(back_to_profiles(&urls, done).into_response())
}

/// Deletes the profile `id` here now, queueing its hub account's and invite's removal;
/// the done code.
async fn delete_now(
    state: &AppState,
    current: &CurrentProfile,
    id: ProfileId,
) -> Result<&'static str, AppError> {
    let guard = password_login(state);
    let by = current.id();
    let deleted = user(state, move |_, conn| {
        if guard && store::holds_last_admin_password(conn, id)? {
            return Ok(false);
        }
        let name = store::get(conn, id)?.map(|p| p.name).unwrap_or_default();
        super::members::queue_removal(conn, id)?;
        store::delete(conn, id).map_err(profile_error)?;
        admin_log::record(conn, Some(by), admin_log::Act::ProfileDeleted, &name, now())?;
        Ok(true)
    })
    .await?;
    if deleted {
        state.pins().success(id);
        tracing::info!(profile = id.0, "profile deleted");
        super::members::remove_now(state).await;
        Ok("deleted")
    } else {
        Ok("last-admin-password")
    }
}

#[derive(Template)]
#[template(path = "profile_delete.html")]
struct DeletePage {
    layout: Layout,
    profile: ProfileView,
    action: String,
    export_action: String,
    folder: String,
    exported: Option<u64>,
    mismatch: bool,
    /// Whether the profile has a member account on the hub (deleted after a delay).
    on_hub: bool,
}

/// The query of the delete confirmation.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct DeleteQuery {
    exported: Option<u64>,
    mismatch: Option<String>,
}

/// `GET /settings/profiles/{id}/delete` (admin): the delete confirmation (type the
/// name; export first; the export folder is kept).
pub(crate) async fn confirm_delete(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    query: Result<Query<DeleteQuery>, QueryRejection>,
) -> Result<Html<String>, AppError> {
    let id = ProfileId(parse_id(&id)?);
    if action != "delete" {
        return Err(AppError::NotFound);
    }
    let query = query.map(|Query(q)| q).unwrap_or_default();
    let mode = SidebarMode::from_headers(&headers);
    let s = state.clone();
    let (profile, sidebar) = state
        .db(move |conn| {
            let profile = store::get(&s.userdata().lock(), id)?.ok_or(AppError::NotFound)?;
            // The last admin is never deleted: no page asks.
            if store::is_last_admin(&s.userdata().lock(), id)? {
                return Err(AppError::NotFound);
            }
            Ok((profile, sidebar::build(conn, &s, mode, &Focus::None)?))
        })
        .await?;
    let urls = state.urls();
    let folder = state
        .exporter()
        .profile_dir(id, &profile.name)
        .strip_prefix(state.library().root())
        .map_or_else(
            |_| state.exporter().profile_dir(id, &profile.name),
            std::path::Path::to_path_buf,
        )
        .display()
        .to_string();
    let on_hub = super::hub::hub_account(&state, id)
        .await?
        .is_some_and(|a| a.on_hub());
    render(&DeletePage {
        on_hub,
        layout: Layout::new(&state, &current, "Delete a profile", sidebar),
        action: urls.manage_profile(id.0, "delete"),
        export_action: urls.manage_profile(id.0, "export"),
        profile: ProfileView::new(&profile),
        folder,
        exported: query.exported,
        mismatch: query.mismatch.is_some(),
    })
}

#[cfg(test)]
mod tests {
    /// My profile's starting colors for Custom are the built-in themes' own.
    #[test]
    fn theme_colors_match_the_stylesheet() {
        let style = include_str!("../../../assets/style.css");
        for (theme, bg, accent) in super::THEME_COLORS {
            let selector = if *theme == "light" {
                ":root {".to_owned()
            } else {
                format!(":root[data-theme=\"{theme}\"] {{")
            };
            let start = style
                .find(&selector)
                .unwrap_or_else(|| panic!("{selector}"));
            let block = &style[start..start + style[start..].find('}').unwrap()];
            assert!(block.contains(&format!("--bg: {bg};")), "{theme} bg");
            assert!(
                block.contains(&format!("--accent: {accent};")),
                "{theme} accent"
            );
        }
        // Every built-in theme but Auto and Custom.
        let builtin: Vec<&str> = super::THEMES
            .iter()
            .map(|(v, _)| *v)
            .filter(|v| !v.is_empty() && *v != "custom")
            .collect();
        let listed: Vec<&str> = super::THEME_COLORS.iter().map(|(t, _, _)| *t).collect();
        assert_eq!(builtin, listed);
    }

    use super::*;

    #[test]
    fn a_placeholder_name_is_not_offered_to_the_invited() {
        assert_eq!(given_name("Invited 2026-11-23"), "");
        assert_eq!(given_name("Invited 2026-11-23 (2)"), "");
        assert_eq!(given_name("Grandma"), "Grandma");
        assert_eq!(given_name("Invited guest"), "Invited guest");
    }

    #[test]
    fn the_summary_names_fonts_as_the_panel_does() {
        let settings = ProfileSettings::parse(r#"{"font":"pt-serif","size":"5"}"#);
        assert_eq!(reader_summary(&settings), "PT Serif font, text size 19px");
        let settings = ProfileSettings::parse(r#"{"size":"0"}"#);
        assert_eq!(reader_summary(&settings), "text size 14px");
        let settings = ProfileSettings::parse(r#"{"size":"14"}"#);
        assert_eq!(reader_summary(&settings), "text size 28px");
        let settings = ProfileSettings::parse(r#"{"font":"serif"}"#);
        assert_eq!(reader_summary(&settings), "serif font");
    }

    #[test]
    fn the_summary_shows_the_steps_values() {
        let settings = ProfileSettings::parse(r#"{"leading":"0","width":"5"}"#);
        assert_eq!(
            reader_summary(&settings),
            "line spacing 1.2, text width 832px"
        );
        let settings = ProfileSettings::parse(r#"{"leading":"7","width":"7"}"#);
        assert_eq!(reader_summary(&settings), "line spacing 2, full text width");
    }

    #[test]
    fn the_summary_names_the_line_highlight() {
        let settings = ProfileSettings::parse(r#"{"highlight":"4"}"#);
        assert_eq!(reader_summary(&settings), "line highlight for 4 s");
        let settings = ProfileSettings::parse(r#"{"highlight":"off"}"#);
        assert_eq!(reader_summary(&settings), "no line highlight");
    }
}
