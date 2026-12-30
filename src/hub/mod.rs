//! The hub: `shelfgauge hub --data <dir>` stores libraries with their accounts
//! (`name.handle`, [`address`]), devices, publications and encrypted sync records, and
//! never sees plaintext, passwords or keys (`docs/ARCHITECTURE.md`, "V2: hub").
//!
//! A hub's data directory holds `hub.toml` ([`config`]), `hub.sqlite` (the database)
//! and `blobs/` (one file per publication blob). [`Hub`] opens it; [`HubState`] and
//! [`router`] serve it over HTTP (axum, no TLS of its own: a reverse proxy adds HTTPS).
//!
//! Authentication is a bearer token (`Authorization: Bearer <token>`): a library's own
//! token, issued when the library is created, or a device token, issued when a person
//! signs in or redeems an invite or the owner's phone is paired. Every call is bound to
//! the token's library (and a device's to its account); another library's publication
//! answers like a missing one. The hub sets no cookies and checks no `Origin` (a bearer header is
//! no ambient credential, so there is nothing to forge across sites) and sends no
//! CORS headers. Requests pass the request trace, the hardening headers and the `Host`
//! check shared with the library server.
//!
//! Never logged: tokens, pairing and invite secrets, hub invite codes and their hashes,
//! login keys, salts, key bundles, invite payloads, addresses, names and handles,
//! public ids, publication ids (only route templates are logged) and request bodies.
//! Libraries and accounts appear as `library = N` and `account = N`, internal ids.

pub mod check;
pub mod config;
pub mod machine;
pub mod network;
pub mod operator;
pub mod registration;
pub mod shed;

mod api;
mod blobs;
mod client_log;
mod held;
mod library_keys;
mod limits;
mod mail;
mod mailbox;
mod recovery;
mod remote;
mod shell;
mod store;

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::logging::in_current_span;
use crate::publication::format::PublicationId;
use crate::storage::StorageError;
use crate::web::HostAllowlist;
use crate::web::security::{request_host, set_hardening_headers};
use crate::web::trace;
use limits::{DAY, HOUR, MINUTE};

use blobs::BlobStore;
use config::HubConfig;
use limits::{DeviceLimiter, IpRange, LoginLimiter, WindowLimiter};

pub use api::ACCOUNT_HEADER;
pub use held::{MAX_HELD, MAX_HELD_PER_TOKEN, WAIT_MAX};
pub use shelfgauge_core::address;
pub use store::{
    AccountInfo, DeviceInfo, Expired, LibraryLimits, LibraryQuotas, LibrarySummary,
    MAX_LIBRARY_ACCOUNTS, PAIRING_TTL, Role, Standing, Usage,
};

/// The hub protocol this build speaks (V3 is 3; V2's hubs named none). A library and
/// the hub reader check it in `GET /api/info` before anything else.
pub const PROTOCOL: u16 = 3;

/// The protocols this hub accepts from libraries and readers (`protocol` in
/// `GET /api/info`): a new hub keeps `min` for at least one release after a change, so
/// the libraries of the previous release keep working (the hub is updated first).
pub const PROTOCOLS: crate::publication::format::VersionRange =
    crate::publication::format::VersionRange {
        min: PROTOCOL,
        max: PROTOCOL,
    };

/// The limits a format or the protocol depends on, which no setting changes (V3
/// Phase 41, decision 1), as `(name, value)`: published in `GET /api/info` and
/// listed by `shelfgauge hub limits`.
pub fn fixed_limits() -> Vec<(&'static str, String)> {
    vec![
        ("protocol", format!("{}..={}", PROTOCOLS.min, PROTOCOLS.max)),
        ("max_record_bytes", api::MAX_RECORD_BYTES.to_string()),
        ("max_sync_records", api::MAX_SYNC_RECORDS.to_string()),
        ("max_sync_body_bytes", api::SYNC_BODY_LIMIT.to_string()),
        ("max_group_body_bytes", api::GROUP_BODY_LIMIT.to_string()),
        (
            "max_catalog_blob_bytes",
            api::MAX_CATALOG_BLOB_BYTES.to_string(),
        ),
        ("max_library_accounts", MAX_LIBRARY_ACCOUNTS.to_string()),
        ("wait_max_secs", WAIT_MAX.to_string()),
        ("pairing_ttl_secs", PAIRING_TTL.to_string()),
        (
            "registration_challenge_ttl_secs",
            registration::CHALLENGE_TTL.to_string(),
        ),
        (
            "registration_puzzles",
            shelfgauge_core::pow::PUZZLES.to_string(),
        ),
        ("max_login_delay_secs", limits::MAX_LOGIN_DELAY.to_string()),
    ]
}

/// The file name of a hub's config file in its data directory.
pub const CONFIG_FILE: &str = "hub.toml";

/// The file name of a hub's database in its data directory.
pub const DATABASE_FILE: &str = "hub.sqlite";

/// The file in the data directory that holds the process id of the hub serving it
/// ([`PidLock`]); `shelfgauge hub reload` signals that process.
pub const PID_FILE: &str = "hub.pid";

/// The empty file a serving hub keeps locked ([`PidLock`]): separate from
/// [`PID_FILE`], since a lock on Windows keeps other handles from reading the file.
pub const LOCK_FILE: &str = "hub.lock";

/// The `Content-Security-Policy` of every hub response: the reader app's scripts and
/// WASM from the hub itself, images through `blob:` URLs, no inline code, no framing
/// (concept §11).
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; \
     script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; font-src 'self'; img-src 'self' blob:; \
     connect-src 'self'; worker-src 'self'; manifest-src 'self'; base-uri 'none'; \
     form-action 'none'; frame-ancestors 'none'";

/// Errors of the hub: opening it, and the answers of its API.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HubError {
    /// The directory is not a hub's data directory (it has no `hub.toml`).
    #[error(
        "{} is not a hub data directory (no {CONFIG_FILE}); `shelfgauge hub --data <dir>` \
         creates one",
        .0.display()
    )]
    NotAHub(PathBuf),
    /// The config file cannot be read or is invalid.
    #[error(transparent)]
    Config(#[from] crate::Error),
    /// Another hub process serves this data directory (its [`PID_FILE`] is locked).
    #[error("another hub serves this data directory (it holds {LOCK_FILE})")]
    AlreadyServing,
    /// A database operation failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Reading or writing a blob file failed.
    #[error("blob storage error: {0}")]
    Io(#[from] std::io::Error),
    /// The data folder's database is not a V3 hub's (a V2 hub's, another program's):
    /// a V3 hub starts with an empty data folder (V3 concept, decision 12).
    #[error(
        "the hub database is not one of this shelfgauge (a hub of an older version, or \
         another program's); a hub of this version starts with an empty data directory: \
         move the old one aside, or give another `--data`"
    )]
    OtherDatabase,
    /// The request has no valid token.
    #[error("a valid token is required")]
    Unauthorized,
    /// The token may not do this (a member's device publishing, a library token
    /// acting as a device, the owner leaving).
    #[error("not allowed: {0}")]
    Forbidden(&'static str),
    /// The publication, blob, device, account or route does not exist (or is another
    /// library's).
    #[error("not found")]
    NotFound,
    /// The publication was taken down by the hub's operator.
    #[error("the publication was taken down")]
    Gone,
    /// Creating a library needs a valid hub invite code.
    #[error("creating a library on this hub needs a valid invite code")]
    InviteRequired,
    /// The pairing or invite secret is wrong, used up or expired.
    #[error("the pairing secret or invite is not valid, used or expired")]
    InvalidSecret,
    /// The address or the password is wrong (never told apart).
    #[error("the address or the password is wrong")]
    InvalidLogin,
    /// The name is taken by another account of the library, or held after a deleted one.
    #[error("this name is taken in the library, or was until not long ago")]
    NameTaken,
    /// The handle, or one that looks like it, is taken by another library on the hub
    /// or was retired.
    #[error("this handle, or one that looks like it, is taken on the hub")]
    HandleTaken,
    /// The account has as many devices as allowed: one of them must be removed first.
    #[error("the account has as many devices as allowed; remove one first")]
    DeviceLimit(Vec<DeviceInfo>),
    /// The key bundle was written by another device since this one read it: read it
    /// again.
    #[error("the key bundle changed since it was read; read it again")]
    BundleChanged,
    /// A library's restore from its recovery code waits for its delay (V3 Phase 48.1,
    /// S36); the Unix time it ends.
    #[error("the library's restore waits until its delay ends")]
    RecoveryPending(i64),
    /// A library's restore was not started (or was cancelled by the library).
    #[error("no restore of this library was started, or the library cancelled it")]
    RecoveryNotStarted,
    /// A restore of a backup was refused: the account holds records already.
    #[error("the account holds personal records already; a restore goes only into an empty one")]
    NotEmpty,
    /// A quota of the library (or the hub's library limit) is used up.
    #[error("the quota of {0} is used up")]
    Quota(&'static str),
    /// The hub stores as many bytes as `[limits] max_total_bytes` allows.
    #[error("the hub is full and accepts no new data for now")]
    Full,
    /// This client address created as many libraries today as the hub allows; retry
    /// after the duration.
    #[error("this hub allows only a few new libraries a day from one address")]
    LibraryLimit(Duration),
    /// Registration is closed on this hub (`[libraries] registration = "closed"`).
    #[error("this hub creates no new libraries")]
    RegistrationClosed,
    /// Registration pauses for now (a flood, or the operator); retry after the
    /// duration.
    #[error("this hub creates no new libraries for now; try again later")]
    RegistrationPaused(Duration),
    /// No library may be registered from the client's network.
    #[error("this hub creates no libraries from this network")]
    RegistrationDenied,
    /// The operator paused all mail (V3 Phase 56): letters, also within one library,
    /// access and book requests, and libraries' answers; retry after the duration.
    #[error("the hub's operator paused all mail on this hub for now; try again later")]
    MailPaused(Duration),
    /// The hub is shedding load (Phase A): requests wait too long for the database;
    /// retry after the duration.
    #[error("the hub is busy; try again in a moment")]
    Busy(Duration),
    /// The proof of work is missing, wrong, expired or used: get a new challenge.
    #[error("the proof of work is missing, wrong or expired; get a new challenge")]
    InvalidProof,
    /// The library was used (or established): its handle can no longer be changed.
    #[error("the library is in use: its handle can no longer be changed")]
    HandleHeld,
    /// A person's name is chosen for good (V3 Phase 54).
    #[error("a name on the hub is chosen for good and cannot be changed")]
    NameFixed,
    /// The library created as many invites of new members today as the hub allows;
    /// retry after the duration.
    #[error("the library created as many invites today as the hub allows")]
    InviteLimit(Duration),
    /// No library has this address (or it is suspended).
    #[error("no library has this address")]
    NoSuchAddress,
    /// Whoever had this address was deleted; it is held (V3 Phase 54).
    #[error("whoever had this address is no longer here")]
    AddressGone,
    /// The address is a person's or a pattern: only libraries are looked up for now.
    #[error("only a library's address can be looked up")]
    NotALibrary,
    /// The address is on another hub, and this one does not reach it.
    #[error("the address is on another hub")]
    OtherHub,
    /// This hub exchanges nothing with other hubs (`[network]`, V3 Phase 58).
    #[error("this hub exchanges nothing with other hubs")]
    NoExchange,
    /// The operator does not let this hub exchange with that one.
    #[error("this hub does not exchange with that hub")]
    PeerDenied,
    /// The other hub publishes another key than before: nothing is exchanged with it
    /// until the operator looked at it.
    #[error("the other hub's key changed; its exchange with this hub is stopped for now")]
    PeerKeyChanged,
    /// The other hub gave no usable answer: whether it did what was asked is unknown.
    #[error("the other hub does not answer; try again later")]
    PeerUnreachable,
    /// The other hub refused the call of this hub.
    #[error("the other hub refused the request")]
    PeerRefused,
    /// A call between hubs whose signature is missing or not of the hub it names.
    #[error("the call is not signed by the hub it names")]
    BadStamp,
    /// A call between hubs for a hub of another name.
    #[error("the call is for another hub")]
    WrongHub,
    /// A call between hubs whose time is far from this hub's clock.
    #[error("the call's time is too far from this hub's clock")]
    WrongClock,
    /// A call between hubs of a version or operation this hub does not know.
    #[error("this hub does not know this kind of call")]
    Unsupported,
    /// The reply token is not one this hub's people gave to that library, or no longer
    /// (V3 Phase 58.1; told between hubs only, a library gets `Unauthorized`).
    #[error("the reply token is gone")]
    TokenGone,
    /// New keys of a library refused (unsigned, not following the current ones).
    #[error("{0}")]
    KeyChange(&'static str),
    /// A library card refused (its signature, binding or a field).
    #[error("{0}")]
    InvalidCard(&'static str),
    /// A record for one's own library's mailbox: members ask through their account.
    #[error("members ask their own library through their account, not its mailbox")]
    OwnLibrary,
    /// The library has published no keys: nothing can be sealed to it yet.
    #[error("the library has published no keys yet")]
    NoKeys,
    /// The record is sealed to keys the library no longer has as its current ones:
    /// look the library up again.
    #[error("the library's keys changed; look it up again")]
    StaleKeys,
    /// The library's mailbox holds as many bytes as the hub allows.
    #[error("the library's mailbox is full")]
    MailboxFull,
    /// The sender's library is in probation: it writes nothing to other libraries.
    #[error("a library in probation writes nothing to other libraries")]
    Probation,
    /// The library blocked the sender.
    #[error("this library does not take requests from this account")]
    Blocked,
    /// The library takes no requests: its card says `closed`, it has no card, or it is
    /// in probation (V3 Phase 50).
    #[error("this library takes no requests")]
    Closed,
    /// The sender has an open request in this library's mailbox already.
    #[error("a request to this library is open already")]
    RequestOpen,
    /// The hub shares no books between libraries (`[lending] outsiders = false`, V3
    /// Phase 52).
    #[error("this hub does not share books between libraries")]
    SharingOff,
    /// The sender asked this library for as many books today as the hub allows (V3
    /// Phase 52); retry after the duration.
    #[error("as many books were asked of this library today as the hub allows")]
    BookLimit(Duration),
    /// The person takes no letters from this account (not allowed, or blocked: the
    /// sender is not told which).
    #[error("this person takes no letters from you")]
    NotAllowed,
    /// The person has no mail key yet (signed in on no device that holds the
    /// personal key).
    #[error("this person cannot receive letters yet")]
    NoMailKey,
    /// A letter not sealed to the person's current mail key.
    #[error("the person's mail key changed; look the address up again")]
    StaleMailKey,
    /// A letter sealed with another key of the sender than the one the hub holds (a
    /// device with an older key, or a library whose keys differ): the recipient could
    /// not open it.
    #[error("this letter is sealed with an older key of yours")]
    StaleSenderKey,
    /// A library's reply without a letter of that person to answer.
    #[error("a library replies only to a letter it got from that person")]
    NoReplyAllowance,
    /// As many letters today as the hub allows (the sender's, its library's, or new
    /// correspondents).
    #[error("as many letters were written today as the hub allows")]
    MailLimit(Duration),
    /// The record id was used before (by another sender, or withdrawn).
    #[error("this record id was used before")]
    RecordIdUsed,
    /// The request body is larger than allowed.
    #[error("the request body is too large")]
    TooLarge,
    /// The request is malformed.
    #[error("bad request: {0}")]
    BadRequest(&'static str),
    /// Too many requests; retry after the duration.
    #[error("too many requests")]
    RateLimited(Duration),
    /// The hub's operator suspended the library or the account: it may read, sign in
    /// and look after its devices and password, nothing else.
    #[error("the hub's operator suspended this library or account; it can only read for now")]
    Suspended,
    /// The library's admin deleted the account; until it goes it may read, sign in,
    /// export and leave, nothing else.
    #[error("the library's admin deleted this account; it can only read until it goes")]
    Deleting,
}

impl HubError {
    /// The status and the stable error code of the JSON answer.
    pub(crate) fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden(_) => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::Gone => (StatusCode::GONE, "taken_down"),
            Self::InviteRequired => (StatusCode::FORBIDDEN, "invite_required"),
            Self::InvalidSecret => (StatusCode::FORBIDDEN, "invalid_secret"),
            Self::InvalidLogin => (StatusCode::FORBIDDEN, "invalid_login"),
            Self::NameTaken => (StatusCode::CONFLICT, "name_taken"),
            Self::HandleTaken => (StatusCode::CONFLICT, "handle_taken"),
            Self::DeviceLimit(_) => (StatusCode::CONFLICT, "device_limit"),
            Self::BundleChanged => (StatusCode::CONFLICT, "bundle_changed"),
            Self::RecoveryPending(_) => (StatusCode::CONFLICT, "recovery_pending"),
            Self::RecoveryNotStarted => (StatusCode::CONFLICT, "recovery_not_started"),
            Self::NotEmpty => (StatusCode::CONFLICT, "not_empty"),
            Self::Quota(_) => (StatusCode::FORBIDDEN, "quota_exceeded"),
            Self::Full => (StatusCode::INSUFFICIENT_STORAGE, "hub_full"),
            Self::LibraryLimit(_) => (StatusCode::TOO_MANY_REQUESTS, "library_limit"),
            Self::RegistrationClosed => (StatusCode::FORBIDDEN, "registration_closed"),
            Self::RegistrationPaused(_) => (StatusCode::SERVICE_UNAVAILABLE, "registration_paused"),
            Self::RegistrationDenied => (StatusCode::FORBIDDEN, "registration_denied"),
            Self::MailPaused(_) => (StatusCode::SERVICE_UNAVAILABLE, "mail_paused"),
            Self::Busy(_) => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            Self::InvalidProof => (StatusCode::FORBIDDEN, "invalid_proof"),
            Self::HandleHeld => (StatusCode::CONFLICT, "handle_held"),
            Self::NameFixed => (StatusCode::CONFLICT, "name_fixed"),
            Self::InviteLimit(_) => (StatusCode::TOO_MANY_REQUESTS, "invite_limit"),
            Self::NoSuchAddress => (StatusCode::NOT_FOUND, "no_such_address"),
            Self::AddressGone => (StatusCode::GONE, "gone"),
            Self::NotALibrary => (StatusCode::BAD_REQUEST, "not_a_library"),
            Self::OtherHub => (StatusCode::BAD_REQUEST, "other_hub"),
            // Never 401 (a person's token) nor 5xx (this hub does not work).
            Self::NoExchange => (StatusCode::FORBIDDEN, "no_exchange"),
            Self::PeerDenied => (StatusCode::FORBIDDEN, "hub_denied"),
            Self::PeerKeyChanged => (StatusCode::FORBIDDEN, "hub_key_changed"),
            Self::PeerUnreachable => (StatusCode::FAILED_DEPENDENCY, "peer_unreachable"),
            Self::PeerRefused => (StatusCode::FAILED_DEPENDENCY, "peer_refused"),
            Self::BadStamp => (StatusCode::FORBIDDEN, "bad_stamp"),
            Self::WrongHub => (StatusCode::MISDIRECTED_REQUEST, "wrong_hub"),
            Self::WrongClock => (StatusCode::BAD_REQUEST, "wrong_clock"),
            Self::Unsupported => (StatusCode::BAD_REQUEST, "unsupported"),
            Self::TokenGone => (StatusCode::GONE, "token_gone"),
            Self::KeyChange(_) => (StatusCode::CONFLICT, "key_change"),
            Self::InvalidCard(_) => (StatusCode::BAD_REQUEST, "invalid_card"),
            Self::OwnLibrary => (StatusCode::BAD_REQUEST, "own_library"),
            Self::NoKeys => (StatusCode::CONFLICT, "no_keys"),
            Self::StaleKeys => (StatusCode::CONFLICT, "stale_keys"),
            Self::MailboxFull => (StatusCode::PAYLOAD_TOO_LARGE, "mailbox_full"),
            Self::Probation => (StatusCode::FORBIDDEN, "probation"),
            Self::Blocked => (StatusCode::FORBIDDEN, "blocked"),
            Self::Closed => (StatusCode::FORBIDDEN, "closed"),
            Self::RequestOpen => (StatusCode::CONFLICT, "request_open"),
            Self::SharingOff => (StatusCode::FORBIDDEN, "sharing_off"),
            Self::BookLimit(_) => (StatusCode::TOO_MANY_REQUESTS, "book_limit"),
            Self::NotAllowed => (StatusCode::FORBIDDEN, "not_allowed"),
            Self::NoMailKey => (StatusCode::CONFLICT, "no_mail_key"),
            Self::StaleMailKey => (StatusCode::CONFLICT, "stale_keys"),
            Self::StaleSenderKey => (StatusCode::CONFLICT, "stale_sender_key"),
            Self::NoReplyAllowance => (StatusCode::FORBIDDEN, "no_reply_allowance"),
            Self::MailLimit(_) => (StatusCode::TOO_MANY_REQUESTS, "mail_limit"),
            Self::RecordIdUsed => (StatusCode::CONFLICT, "record_id_used"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, "bad_request"),
            Self::RateLimited(_) => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Suspended => (StatusCode::FORBIDDEN, "suspended"),
            Self::Deleting => (StatusCode::FORBIDDEN, "deleting"),
            Self::NotAHub(_)
            | Self::AlreadyServing
            | Self::OtherDatabase
            | Self::Config(_)
            | Self::Storage(_)
            | Self::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl IntoResponse for HubError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        let message = if status == StatusCode::INTERNAL_SERVER_ERROR {
            // The request span carries the route; the error has no secrets or paths.
            tracing::error!(error = %self, "internal error");
            "internal error".to_owned()
        } else {
            self.to_string()
        };
        let mut body = serde_json::json!({ "error": code, "message": message });
        if let Self::RecoveryPending(ready_at) = &self {
            body["ready_at"] = serde_json::json!(ready_at);
        }
        if let Self::DeviceLimit(devices) = &self {
            body["devices"] = api::device_list(devices, None);
        }
        let mut response = (status, axum::Json(body)).into_response();
        if let Some(refused) = operator::Refused::by_limit(code) {
            response.extensions_mut().insert(refused);
        }
        if let Self::Unauthorized = self {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        if let Self::RateLimited(wait)
        | Self::LibraryLimit(wait)
        | Self::RegistrationPaused(wait)
        | Self::MailPaused(wait)
        | Self::Busy(wait)
        | Self::BookLimit(wait)
        | Self::MailLimit(wait)
        | Self::InviteLimit(wait) = self
        {
            // Rounded up: a client that waits this long gets through.
            let secs = (wait.as_secs() + u64::from(wait.subsec_nanos() > 0))
                .max(1)
                .to_string();
            if let Ok(value) = HeaderValue::from_str(&secs) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

impl From<rusqlite::Error> for HubError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e.into())
    }
}

/// The 500 answer of a panicking handler (the panic hook has logged it).
fn panic_response() -> Response {
    let body = serde_json::json!({ "error": "internal", "message": "internal error" });
    (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(body)).into_response()
}

/// A secret of the hub protocol: a library or device token, a pairing or invite
/// secret, a hub invite code. 32 random bytes as unpadded base64url; the hub stores
/// only [`hash`](Self::hash). `Debug` hides the value, and there is no `Display`.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::Secret;
///
/// let secret = Secret::generate().unwrap();
/// assert_eq!(secret.as_str().len(), 43);
/// assert_eq!(format!("{secret:?}"), "Secret(..)");
/// assert_eq!(Secret::from_text(secret.as_str()).hash(), secret.hash());
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// A new random secret.
    pub fn generate() -> Result<Self, HubError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| StorageError::Random(e.to_string()))?;
        Ok(Self(URL_SAFE_NO_PAD.encode(bytes)))
    }

    /// A secret received from a client (not checked: lookups find it or not).
    pub fn from_text(text: &str) -> Self {
        Self(text.to_owned())
    }

    /// The secret's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The SHA-256 of the text: what the hub stores.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The public id of a library, an account or a member invite: 128 random bits, 32
/// lowercase hex digits in the API. Never logged; `Debug` hides it.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::AccountId;
///
/// let id = AccountId::new([0x0f; 16]);
/// assert_eq!(id.to_string(), "0f".repeat(16));
/// assert_eq!(id.to_string().parse::<AccountId>().ok(), Some(id));
/// assert_eq!(format!("{id:?}"), "AccountId(..)");
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccountId([u8; 16]);

impl AccountId {
    /// The id with these bytes.
    pub fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// A new random id.
    pub fn generate() -> Result<Self, HubError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| StorageError::Random(e.to_string()))?;
        Ok(Self(bytes))
    }

    /// The id's bytes.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountId(..)")
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The same hex form as publication ids.
        PublicationId::new(self.0).fmt(f)
    }
}

impl FromStr for AccountId {
    type Err = HubError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<PublicationId>()
            .map(|id| Self(*id.as_bytes()))
            .map_err(|_| HubError::BadRequest("invalid id"))
    }
}

/// The current time in Unix seconds, replaceable in tests.
type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The largest terms of use file read, in bytes.
pub const MAX_TERMS_BYTES: u64 = 64 * 1024;

/// Publications, or libraries and accounts, deleted per transaction by
/// [`Hub::expire`].
const EXPIRY_BATCH: usize = 20;

/// The pause between two expiry transactions, so waiting requests get the database.
const EXPIRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// An opened hub data directory: its config, database and blobs.
pub struct Hub {
    dir: PathBuf,
    /// Replaced as a whole by [`reload`](Self::reload).
    config: RwLock<Arc<HubConfig>>,
    /// The SHA-256 of the `hub.toml` text in force (zeros: none was read).
    config_hash: RwLock<[u8; 32]>,
    /// The text of `[operator] terms_file`, read when the hub is opened or reloaded.
    terms: RwLock<Option<Arc<str>>>,
    /// The one writing connection (and every read of the CLI's commands).
    db: Mutex<Connection>,
    /// Read-only connections serving the requests that only read (Phase A, decision 3):
    /// WAL gives each read a consistent snapshot beside the writer.
    readers: crate::storage::ReadPool,
    /// The size of `readers`, `[server] db_readers` resolved.
    reader_count: u32,
    blobs: BlobStore,
    /// The open-files limit the serving process raised at its start (Phase A); unset
    /// for the CLI and in tests.
    open_files: std::sync::OnceLock<machine::OpenFiles>,
    /// The marks of calls that read, written once a minute ([`flush_seen`](Self::flush_seen)).
    seen: Mutex<store::SeenBatch>,
    /// SQLite's settings of every connection (Phase A, decision 10).
    tuning: store::Tuning,
    /// The connection of the minute's checkpoint, opened at its first use: never the
    /// writer's, so a request never waits for a checkpoint.
    checkpointer: Mutex<Option<Connection>>,
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

/// The result of [`Hub::open`].
#[derive(Debug)]
pub struct OpenedHub {
    /// The hub.
    pub hub: Hub,
    /// Whether the data directory (its `hub.toml`) was created now.
    pub created: bool,
}

/// What [`Hub::reload`] put in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reloaded {
    /// The keys whose new values wait for a restart ([`config::RESTART_ONLY`]).
    pub restart_needed: Vec<&'static str>,
    /// The keys whose values changed and are in force now.
    pub changed: Vec<String>,
    /// [`HubConfig::warnings`] of the new values.
    pub warnings: Vec<String>,
}

impl Hub {
    /// Opens the hub in `dir`; with `create`, a missing directory and `hub.toml` are
    /// created first. Without it, `dir` must already be a hub. A database that is not a
    /// V3 hub's is refused ([`HubError::OtherDatabase`]).
    pub fn open(dir: &Path, create: bool) -> Result<OpenedHub, HubError> {
        let config_path = dir.join(CONFIG_FILE);
        let created = if create {
            std::fs::create_dir_all(dir).map_err(|e| crate::Error::io(dir, e))?;
            HubConfig::create_default(&config_path)?
        } else if config_path.is_file() {
            false
        } else {
            return Err(HubError::NotAHub(dir.to_owned()));
        };
        let (config, hash) = load_config(&config_path)?;
        let hub = Self::with_config(dir, config)?;
        *hub.config_hash.write().unwrap_or_else(|e| e.into_inner()) = hash;
        Ok(OpenedHub { hub, created })
    }

    /// Opens the database and blobs in `dir` with `config` instead of `hub.toml` (the
    /// directory must exist), and reads the terms of use file (a missing one is no
    /// terms; a larger one than [`MAX_TERMS_BYTES`] or one that is not UTF-8 is an
    /// error).
    pub fn with_config(dir: &Path, mut config: HubConfig) -> Result<Self, HubError> {
        let path = dir.join(DATABASE_FILE);
        let conn = store::open(&path)?;
        let terms = read_terms(dir, &config.operator.terms_file)?;
        config.resolve(&machine::Machine::detect(dir), store::total_bytes(&conn)?);
        let reader_count = config.db_readers();
        let auto = config.auto();
        let tuning = store::Tuning {
            cache_bytes: machine::cache_per_connection(auto.db_cache_bytes, reader_count + 1),
            mmap_bytes: auto.db_mmap_bytes,
        };
        store::tune(&conn, tuning)?;
        tracing::debug!(
            cache_mib = tuning.cache_bytes >> 20,
            mmap_mib = tuning.mmap_bytes >> 20,
            connections = reader_count + 1,
            "database settings"
        );
        // Opened after the migration: readers never change the schema.
        let readers = crate::storage::open_read_pool_with(&path, reader_count, move |conn| {
            store::tune(conn, tuning)
        })?;
        Ok(Self {
            dir: dir.to_owned(),
            config: RwLock::new(Arc::new(config)),
            config_hash: RwLock::new([0; 32]),
            terms: RwLock::new(terms.map(Arc::from)),
            db: Mutex::new(conn),
            readers,
            reader_count,
            blobs: BlobStore::new(dir.join("blobs")),
            open_files: std::sync::OnceLock::new(),
            seen: Mutex::new(store::SeenBatch::default()),
            tuning,
            checkpointer: Mutex::new(None),
        })
    }

    /// SQLite's settings of the hub's connections.
    pub fn tuning(&self) -> store::Tuning {
        self.tuning
    }

    /// Copies the WAL back into the database without waiting for anyone, on a
    /// connection of its own (once a minute, beside the status row): the requests'
    /// commits then rarely reach the WAL's threshold (`store::WAL_AUTOCHECKPOINT`)
    /// and checkpoint under the writer's turn.
    pub fn checkpoint(&self) -> Result<store::Checkpoint, HubError> {
        let mut slot = self.checkpointer.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let conn = Connection::open(self.dir.join(DATABASE_FILE))?;
            crate::storage::configure(&conn)?;
            *slot = Some(conn);
        }
        let done = store::checkpoint(slot.as_ref().expect("opened above"))?;
        tracing::debug!(busy = done.0, wal = done.1, copied = done.2, "checkpoint");
        Ok(done)
    }

    /// The configuration in force.
    pub fn config(&self) -> Arc<HubConfig> {
        Arc::clone(&self.config.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// The SHA-256 of the `hub.toml` text in force (zeros: the config was given, not
    /// read).
    pub fn config_hash(&self) -> [u8; 32] {
        *self.config_hash.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Appends an action of the operator to the operator log.
    pub fn log_action(&self, action: &operator::Action<'_>, now: i64) -> Result<(), HubError> {
        operator::log(&self.lock(), action, now)
    }

    /// The newest `limit` entries of the operator log (of one library), newest first.
    pub fn log_entries(
        &self,
        library: Option<i64>,
        limit: u32,
    ) -> Result<Vec<operator::LogEntry>, HubError> {
        operator::entries(&self.lock(), library, limit)
    }

    /// The status row the serving hub wrote last, if any.
    pub fn status_row(&self) -> Result<Option<operator::StatusRow>, HubError> {
        operator::read_status(&self.lock())
    }

    /// The hub's libraries and accounts, counted at `now`.
    pub fn counts(&self, now: i64) -> Result<operator::HubCounts, HubError> {
        operator::counts(&self.lock(), now, self.config().libraries.probation_days)
    }

    /// The terms of use, if the hub has them.
    pub fn terms(&self) -> Option<Arc<str>> {
        self.terms.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Reads `hub.toml` and the terms file again and puts them in force, except the
    /// keys of [`config::RESTART_ONLY`], which keep their values until a restart. A
    /// file that cannot be read or is invalid (an unknown key included) changes
    /// nothing: the error says why.
    pub fn reload(&self) -> Result<Reloaded, HubError> {
        let (mut new, hash) = load_config(&self.dir.join(CONFIG_FILE))?;
        let terms = read_terms(&self.dir, &new.operator.terms_file)?;
        // The machine again (a bigger disk, more memory): never continuously.
        let stored = store::total_bytes(&self.lock())?;
        new.resolve(&machine::Machine::detect(&self.dir), stored);
        let old = self.config();
        let restart_needed = old.restart_only_changes(&new);
        let new = old.reloaded(new);
        let before: std::collections::HashMap<_, _> = old.settings().into_iter().collect();
        let changed = (new.settings().into_iter())
            .filter(|(key, value)| before.get(key) != Some(value))
            .map(|(key, _)| key)
            .collect();
        let mut warnings = new.warnings();
        if let Some(warning) = (self.open_files())
            .and_then(|files| machine::open_files_warning(files.soft, new.max_held_calls()))
        {
            warnings.push(warning);
        }
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(new);
        *self.terms.write().unwrap_or_else(|e| e.into_inner()) = terms.map(Arc::from);
        *self.config_hash.write().unwrap_or_else(|e| e.into_inner()) = hash;
        Ok(Reloaded {
            restart_needed,
            changed,
            warnings,
        })
    }

    /// Records the open-files limit the serving process raised at its start: checked
    /// by `reload` and written to the status row.
    pub fn set_open_files(&self, files: machine::OpenFiles) {
        let _ = self.open_files.set(files);
    }

    /// The open-files limit set by [`set_open_files`](Self::set_open_files).
    pub fn open_files(&self) -> Option<machine::OpenFiles> {
        self.open_files.get().copied()
    }

    /// Keeps the marks of a call that read (`last_seen_at`, a day online, a
    /// publication opened) until the next [`flush_seen`](Self::flush_seen).
    pub(crate) fn note_seen(&self, seen: store::SeenBatch) {
        if !seen.is_empty() {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .merge(seen);
        }
    }

    /// Writes the marks kept by `note_seen` in one transaction (Phase A, decision 5):
    /// every minute with the status row, before expiry and at the shutdown. Marks
    /// that cannot be written are kept for the next time.
    pub fn flush_seen(&self) -> Result<(), HubError> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap_or_else(|e| e.into_inner()));
        if seen.is_empty() {
            return Ok(());
        }
        let written = store::write_seen(&self.lock(), &seen);
        if written.is_err() {
            self.note_seen(seen);
        }
        written
    }

    /// A read-only connection of the pool (`query_only`: a write fails with
    /// `SQLITE_READONLY`).
    fn reader(&self) -> Result<crate::storage::PooledReader, HubError> {
        Ok(self.readers.get().map_err(StorageError::from)?)
    }

    /// The read-only connections, `[server] db_readers` resolved.
    pub fn reader_count(&self) -> u32 {
        self.reader_count
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Creates a hub invite code valid for `[libraries] invite_days`; returns it and
    /// its expiry time.
    pub fn invite(&self, now: i64) -> Result<(Secret, i64), HubError> {
        let days = self.config().libraries.invite_days;
        let code = store::create_hub_invite(&self.lock(), days, now)?;
        Ok((code, now + i64::from(days) * 86_400))
    }

    /// Takes the publication `id` down (deletes it whichever library it belongs to,
    /// and refuses the id from now on); returns whether it existed.
    pub fn takedown(&self, id: &PublicationId, now: i64) -> Result<bool, HubError> {
        let library = store::takedown(&self.lock(), id, now)?;
        self.blobs.remove(id)?;
        if let Some(library) = library {
            tracing::info!(library, "publication taken down");
        }
        Ok(library.is_some())
    }

    /// Takes the publication `id` down for the operator: as [`takedown`](Self::takedown),
    /// logged with `reason`, and the owning library gets a notice; returns that
    /// library, if the publication existed.
    pub fn takedown_by_operator(
        &self,
        id: &PublicationId,
        reason: &str,
        now: i64,
    ) -> Result<Option<i64>, HubError> {
        let library = {
            let conn = self.lock();
            let library = store::takedown(&conn, id, now)?;
            let detail = format!("publication={id}");
            operator::log(
                &conn,
                &operator::Action {
                    action: "takedown",
                    library,
                    detail: &detail,
                    reason,
                    ..Default::default()
                },
                now,
            )?;
            if let Some(library) = library {
                operator::add_notice(&conn, library, "takedown", None, &detail, reason, now)?;
            }
            library
        };
        self.blobs.remove(id)?;
        if let Some(library) = library {
            tracing::info!(library, "publication taken down by the operator");
        }
        Ok(library)
    }

    /// Deletes the library `library` for the operator ([`delete_library`](Self::delete_library)),
    /// logged with `reason`; returns whether it existed. Only a suspended library is
    /// deleted, unless `at_once` (`--now`, for plain abuse): reversible before
    /// irreversible (V3 concept 3.6), so its members could export their data first.
    pub fn delete_library_by_operator(
        &self,
        library: i64,
        reason: &str,
        at_once: bool,
        now: i64,
    ) -> Result<bool, HubError> {
        let Some(summary) = self.library(library)? else {
            return Ok(false);
        };
        if summary.state != "suspended" && !at_once {
            return Err(HubError::Forbidden(
                "suspend the library first (its members can still export their data), or \
                 delete it with --now",
            ));
        }
        let deleted = self.delete_library(library, now)?;
        if deleted {
            let detail = if at_once { "now" } else { "" };
            self.log_action(
                &operator::Action {
                    action: "delete-library",
                    library: Some(library),
                    detail,
                    reason,
                    ..Default::default()
                },
                now,
            )?;
        }
        Ok(deleted)
    }

    /// Suspends (`suspend`) or resumes the library `library` for the operator, logged
    /// with `reason` and told to the library; `None`: no such library, else whether its
    /// state changed. A suspended library and its accounts may only read, sign in and
    /// look after devices and passwords.
    pub fn set_library_suspended(
        &self,
        library: i64,
        suspend: bool,
        reason: &str,
        now: i64,
    ) -> Result<Option<bool>, HubError> {
        let conn = self.lock();
        if store::library_quotas(&conn, library)?.is_none() {
            return Ok(None);
        }
        let (state, action) = if suspend {
            ("suspended", "suspend")
        } else {
            ("active", "resume")
        };
        if !store::set_library_state(&conn, library, state)? {
            return Ok(Some(false));
        }
        let entry = operator::Action {
            action,
            library: Some(library),
            reason,
            ..Default::default()
        };
        operator::log(&conn, &entry, now)?;
        let kind = if suspend { "suspended" } else { "resumed" };
        operator::add_notice(&conn, library, kind, None, "", reason, now)?;
        tracing::info!(
            library,
            suspended = suspend,
            "library state changed by the operator"
        );
        Ok(Some(true))
    }

    /// The account with the address `name.handle` (both normalized), if any.
    pub fn account(&self, name: &str, handle: &str) -> Result<Option<AccountInfo>, HubError> {
        store::account_by_address(&self.lock(), name, handle)
    }

    /// Suspends or resumes one account for the operator, logged with `reason` and told
    /// to its library's admin; returns whether its state changed. The library's own
    /// account is refused: suspend the library.
    pub fn set_account_suspended(
        &self,
        account: &AccountInfo,
        suspend: bool,
        reason: &str,
        now: i64,
    ) -> Result<bool, HubError> {
        if account.role == Role::Owner {
            return Err(HubError::Forbidden(
                "this is the library's own account: suspend the library instead",
            ));
        }
        let conn = self.lock();
        let state = if suspend { "suspended" } else { "active" };
        if !store::set_account_state(&conn, account.id, state)? {
            return Ok(false);
        }
        let (action, kind) = if suspend {
            ("account-suspend", "account_suspended")
        } else {
            ("account-resume", "account_resumed")
        };
        let entry = operator::Action {
            action,
            library: Some(account.library),
            account: Some(account.id),
            reason,
            ..Default::default()
        };
        operator::log(&conn, &entry, now)?;
        let id = account.public_id;
        operator::add_notice(&conn, account.library, kind, Some(&id), "", reason, now)?;
        tracing::info!(
            account = account.id,
            suspended = suspend,
            "account state changed by the operator"
        );
        Ok(true)
    }

    /// Deletes one account for the operator, logged with `reason` and told to its
    /// library's admin. Only a suspended account, unless `at_once`; never the
    /// library's own.
    pub fn delete_account_by_operator(
        &self,
        account: &AccountInfo,
        reason: &str,
        at_once: bool,
        now: i64,
    ) -> Result<(), HubError> {
        if account.role == Role::Owner {
            return Err(HubError::Forbidden(
                "this is the library's own account: it ends only with its library",
            ));
        }
        if account.state != "suspended" && !at_once {
            return Err(HubError::Forbidden(
                "suspend the account first (the person can still export their data), or \
                 delete it with --now",
            ));
        }
        let conn = self.lock();
        store::delete_account(&conn, account.id, now)?;
        let entry = operator::Action {
            action: "account-delete",
            library: Some(account.library),
            account: Some(account.id),
            detail: if at_once { "now" } else { "" },
            reason,
        };
        operator::log(&conn, &entry, now)?;
        let id = account.public_id;
        operator::add_notice(
            &conn,
            account.library,
            "account_deleted",
            Some(&id),
            "",
            reason,
            now,
        )?;
        tracing::info!(account = account.id, "account deleted by the operator");
        Ok(())
    }

    /// The operator's message to everyone and when it was set.
    pub fn hub_notice(&self) -> Result<Option<(String, i64)>, HubError> {
        operator::hub_notice(&self.lock())
    }

    /// Sets (or with `None` clears) the operator's message to everyone, logged.
    pub fn set_hub_notice(&self, text: Option<&str>, now: i64) -> Result<(), HubError> {
        let conn = self.lock();
        operator::set_hub_notice(&conn, text, now)?;
        let entry = operator::Action {
            action: if text.is_some() {
                "notice"
            } else {
                "notice-clear"
            },
            detail: text.unwrap_or(""),
            ..Default::default()
        };
        operator::log(&conn, &entry, now)
    }

    /// Sets the own quotas of `library` for the operator, logged with `reason` and told
    /// to the library by a notice; returns whether it exists.
    pub fn set_library_quotas_by_operator(
        &self,
        library: i64,
        quotas: &LibraryQuotas,
        reason: &str,
        now: i64,
    ) -> Result<bool, HubError> {
        let conn = self.lock();
        if !store::set_library_quotas(&conn, library, quotas)? {
            return Ok(false);
        }
        let value = |v: Option<u64>| v.map_or_else(|| "default".to_owned(), |n| n.to_string());
        let detail = format!(
            "max_bytes={} max_publications={}",
            value(quotas.max_bytes),
            value(quotas.max_publications)
        );
        operator::log(
            &conn,
            &operator::Action {
                action: "quota",
                library: Some(library),
                detail: &detail,
                reason,
                ..Default::default()
            },
            now,
        )?;
        operator::add_notice(&conn, library, "quota", None, &detail, reason, now)?;
        tracing::info!(library, "quotas changed by the operator");
        Ok(true)
    }

    /// The notices of `library`, oldest first.
    pub fn notices(&self, library: i64) -> Result<Vec<operator::Notice>, HubError> {
        operator::notices(&self.lock(), library)
    }

    /// Every library with its usage (internal ids, no handles, names or secrets).
    pub fn libraries(&self) -> Result<Vec<LibrarySummary>, HubError> {
        store::libraries(&self.lock(), &self.config().libraries)
    }

    /// Deletes the publications not opened for `publication_expiry_days`, and the
    /// libraries and member accounts idle for `[libraries] expiry_days`, and the member
    /// accounts whose deletion by their admin is due; returns how many publications, and
    /// libraries and accounts together.
    ///
    /// Works in transactions of `EXPIRY_BATCH` and lets requests in between: one
    /// transaction for 1000 idle accounts kept the hub from answering for 12 s
    /// (`.debug/perf-hub.md`).
    pub fn expire(&self, now: i64) -> Result<(usize, usize), HubError> {
        // Expiry reads `last_seen_at` and `last_opened_at`: the marks of the last
        // minute first.
        self.flush_seen()?;
        let days = self.config().limits.publication_expiry_days;
        let mut publications = 0;
        loop {
            let ids = store::expire(&self.lock(), days, now, EXPIRY_BATCH)?;
            self.remove_blobs(&ids);
            publications += ids.len();
            if ids.len() < EXPIRY_BATCH {
                break;
            }
            std::thread::sleep(EXPIRY_PAUSE);
        }
        if publications > 0 {
            tracing::info!(count = publications, "expired publications deleted");
        }
        let days = self.config().libraries.expiry_days;
        let (mut libraries, mut accounts) = (0, 0);
        loop {
            let expired = store::expire_libraries(&mut self.lock(), days, now, EXPIRY_BATCH)?;
            self.remove_blobs(&expired.publications);
            libraries += expired.libraries.len();
            accounts += expired.accounts.len();
            if expired.len() < EXPIRY_BATCH {
                break;
            }
            std::thread::sleep(EXPIRY_PAUSE);
        }
        if libraries > 0 {
            tracing::info!(count = libraries, "idle libraries deleted");
        }
        if accounts > 0 {
            tracing::info!(count = accounts, "idle member accounts deleted");
        }
        // The admins' deletions that are due (`[libraries] deletion_delay_days`).
        let mut deleted = 0;
        loop {
            let ids = store::delete_due_accounts(&self.lock(), now, EXPIRY_BATCH)?;
            deleted += ids.len();
            if ids.len() < EXPIRY_BATCH {
                break;
            }
            std::thread::sleep(EXPIRY_PAUSE);
        }
        if deleted > 0 {
            tracing::info!(count = deleted, "deleted member accounts removed");
        }
        // The libraries nobody used (`[libraries] unused_library_days`, Phase 44).
        let days = self.config().libraries.unused_library_days;
        let mut unused = 0;
        loop {
            let expired = store::expire_unused(&mut self.lock(), days, now, EXPIRY_BATCH)?;
            self.remove_blobs(&expired.publications);
            unused += expired.libraries.len();
            if expired.libraries.len() < EXPIRY_BATCH {
                break;
            }
            std::thread::sleep(EXPIRY_PAUSE);
        }
        if unused > 0 {
            tracing::info!(count = unused, "unused libraries deleted");
        }
        self.sweep_standing(now)?;
        // Restores from a library's recovery code nobody finished (Phase 48.1).
        let stale = recovery::sweep(&self.lock(), recovery::STALE_DAYS, now)?;
        if stale > 0 {
            tracing::info!(count = stale, "unfinished library restores dropped");
        }
        // Mailbox records, tombstones and reply tokens past their time (Phase 49).
        let swept = mailbox::sweep(&self.lock(), now)?;
        if swept != mailbox::Swept::default() {
            tracing::info!(
                records = swept.records,
                reply_tokens = swept.reply_tokens,
                remote_accounts = swept.remote_accounts,
                "expired mailbox records and reply tokens removed"
            );
        }
        // Reply allowances of libraries past their time (Phase 53).
        let allowances = mail::sweep(&self.lock(), now)?;
        if allowances > 0 {
            tracing::info!(count = allowances, "expired reply allowances removed");
        }
        Ok((publications, libraries + accounts + deleted + unused))
    }

    /// The daily sweep of the libraries' standing ([`store::sweep_standing`]); the
    /// libraries established are told.
    fn sweep_standing(&self, now: i64) -> Result<(), HubError> {
        let config = self.config();
        let conn = self.lock();
        let established = store::sweep_standing(&conn, &config.libraries, now)?;
        for library in &established {
            operator::add_notice(&conn, *library, "established", None, "", "", now)?;
        }
        if !established.is_empty() {
            tracing::info!(count = established.len(), "libraries now established");
        }
        Ok(())
    }

    /// Pauses registration until `until` (`None`: lifts the pause) for the operator,
    /// logged with `reason`.
    pub fn set_registration_pause(
        &self,
        until: Option<i64>,
        reason: &str,
        now: i64,
    ) -> Result<(), HubError> {
        let conn = self.lock();
        store::set_registration_pause(&conn, until)?;
        let detail = until.map(|u| format!("until={u}")).unwrap_or_default();
        let action = operator::Action {
            action: if until.is_some() {
                "registration-pause"
            } else {
                "registration-resume"
            },
            detail: &detail,
            reason,
            ..Default::default()
        };
        operator::log(&conn, &action, now)
    }

    /// Until when the operator paused registration, if the pause lasts at `now`.
    pub fn registration_paused_until(&self, now: i64) -> Result<Option<i64>, HubError> {
        store::registration_paused_until(&self.lock(), now)
    }

    /// Pauses all outward mail (mailbox and reply writes) until `until` (`None`: lifts
    /// the pause) for the operator, logged with `reason` (V3 Phase 56).
    pub fn set_mail_pause(
        &self,
        until: Option<i64>,
        reason: &str,
        now: i64,
    ) -> Result<(), HubError> {
        let conn = self.lock();
        store::set_mail_pause(&conn, until)?;
        let detail = until.map(|u| format!("until={u}")).unwrap_or_default();
        let action = operator::Action {
            action: if until.is_some() {
                "mail-pause"
            } else {
                "mail-resume"
            },
            detail: &detail,
            reason,
            ..Default::default()
        };
        operator::log(&conn, &action, now)
    }

    /// Until when the operator paused outward mail, if the pause lasts at `now`.
    pub fn mail_paused_until(&self, now: i64) -> Result<Option<i64>, HubError> {
        store::mail_paused_until(&self.lock(), now)
    }

    /// The libraries' outward counters of the day of `now`, as the serving hub wrote
    /// them last (at most a minute old), by internal library id.
    pub fn library_days(&self, now: i64) -> Result<BTreeMap<i64, operator::LibraryDay>, HubError> {
        operator::library_days(&self.lock(), now.div_euclid(86_400), None)
    }

    /// The outward counters of the day of `now`, all libraries together.
    pub fn status_today(&self, now: i64) -> Result<operator::LibraryDay, HubError> {
        let mut today = operator::LibraryDay::default();
        for day in self.library_days(now)?.values() {
            today.add(day);
        }
        Ok(today)
    }

    /// The mailboxes holding data now, by internal library id.
    pub fn mailboxes(&self) -> Result<BTreeMap<i64, operator::MailboxUse>, HubError> {
        operator::mailboxes(&self.lock())
    }

    /// The read tokens of `library`: the people granted access to its catalog.
    pub fn read_token_count(&self, library: i64) -> Result<u64, HubError> {
        operator::read_token_count(&self.lock(), library)
    }

    /// Writes `registration = <mode>` into `hub.toml` (its comments kept) for the
    /// operator, logged with `reason`; the file is checked before it is replaced. A
    /// serving hub reads it at its next reload.
    pub fn set_registration(
        &self,
        mode: config::Registration,
        reason: &str,
        now: i64,
    ) -> Result<(), HubError> {
        let path = self.dir.join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path).map_err(|e| crate::Error::io(&path, e))?;
        let mut doc: toml_edit::DocumentMut =
            text.parse()
                .map_err(|e: toml_edit::TomlError| crate::Error::ConfigSyntax {
                    path: path.clone(),
                    message: e.to_string(),
                })?;
        let table = doc
            .entry("libraries")
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .ok_or_else(|| crate::Error::ConfigSyntax {
                path: path.clone(),
                message: "`libraries` is not a table".to_owned(),
            })?;
        table["registration"] = toml_edit::value(mode.as_str());
        let text = doc.to_string();
        HubConfig::from_toml(&text, &path)?;
        // Written in place, not replaced by a new file: the file keeps its owner and
        // mode (`setup.sh` makes it `shelfgauge:shelfgauge 0640`).
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| crate::Error::io(&path, e))?;
        std::io::Write::write_all(&mut file, text.as_bytes())
            .map_err(|e| crate::Error::io(&path, e))?;
        self.log_action(
            &operator::Action {
                action: "registration",
                detail: mode.as_str(),
                reason,
                ..Default::default()
            },
            now,
        )
    }

    /// The networks of the deny list.
    pub fn denied_networks(&self) -> Result<Vec<String>, HubError> {
        store::denied_networks(&self.lock())
    }

    /// Adds (`deny`) or removes the network `network` (a stored form, see
    /// [`registration::deny_entry`]) to or from the deny list for the operator, logged
    /// with `reason`; returns whether the list changed.
    pub fn set_denied(
        &self,
        network: &str,
        deny: bool,
        reason: &str,
        now: i64,
    ) -> Result<bool, HubError> {
        let conn = self.lock();
        let changed = if deny {
            store::deny_network(&conn, network, now)?
        } else {
            store::allow_network(&conn, network)?
        };
        if changed {
            let action = operator::Action {
                action: if deny { "deny-add" } else { "deny-remove" },
                detail: network,
                reason,
                ..Default::default()
            };
            operator::log(&conn, &action, now)?;
        }
        Ok(changed)
    }

    /// The public part of this hub's key, as other hubs pin it (V3 Phase 58).
    pub fn network_public(&self) -> Result<[u8; 32], HubError> {
        network::own_public(&self.lock())
    }

    /// The other hubs this one knows (V3 Phase 58), by name.
    pub fn peers(&self) -> Result<Vec<network::Peer>, HubError> {
        network::peers(&self.lock())
    }

    /// Sets the operator's `rule` for the hub `name` (normalized), logged with `reason`;
    /// whether it changed.
    pub fn set_peer_rule(
        &self,
        name: &str,
        rule: network::Rule,
        reason: &str,
        now: i64,
    ) -> Result<bool, HubError> {
        let conn = self.lock();
        let changed = network::set_rule(&conn, name, rule)?;
        if changed {
            let action = operator::Action {
                action: match rule {
                    network::Rule::Allow => "peer-allow",
                    network::Rule::Deny => "peer-deny",
                },
                detail: name,
                reason,
                ..Default::default()
            };
            operator::log(&conn, &action, now)?;
        }
        Ok(changed)
    }

    /// Forgets the pinned key of the hub `name` (normalized), logged with `reason`: the
    /// next contact pins the one it publishes then. Whether there was one.
    pub fn forget_peer_key(&self, name: &str, reason: &str, now: i64) -> Result<bool, HubError> {
        let conn = self.lock();
        let forgotten = network::forget_key(&conn, name)?;
        if forgotten {
            let action = operator::Action {
                action: "peer-forget-key",
                detail: name,
                reason,
                ..Default::default()
            };
            operator::log(&conn, &action, now)?;
        }
        Ok(forgotten)
    }

    /// Ends the probation of `library` now (`extend_days` `None`) or extends it by
    /// that many days, for the operator, logged with `reason` and told to the library;
    /// returns its new end (`None`: no such library).
    pub fn set_probation(
        &self,
        library: i64,
        extend_days: Option<u32>,
        reason: &str,
        now: i64,
    ) -> Result<Option<i64>, HubError> {
        let config = self.config();
        if extend_days.is_some() && config.libraries.probation_days == 0 {
            return Err(HubError::BadRequest(
                "this hub has no probation to extend (`libraries.probation_days` = 0)",
            ));
        }
        let conn = self.lock();
        let Some(end) = store::set_probation(&conn, library, &config.libraries, extend_days, now)?
        else {
            return Ok(None);
        };
        let (action, kind) = match extend_days {
            None => ("probation-end", "probation_ended"),
            Some(_) => ("probation-extend", "probation_extended"),
        };
        let detail = format!("until={end}");
        let entry = operator::Action {
            action,
            library: Some(library),
            detail: &detail,
            reason,
            ..Default::default()
        };
        operator::log(&conn, &entry, now)?;
        operator::add_notice(&conn, library, kind, None, &detail, reason, now)?;
        Ok(Some(end))
    }

    /// Sets (`establish`) or clears the established status of `library` for the
    /// operator (decision 12), logged with `reason` and told to the library; `None`:
    /// no such library, else whether it changed. A cleared library counts its days
    /// online from 0 again.
    pub fn set_established(
        &self,
        library: i64,
        establish: bool,
        reason: &str,
        now: i64,
    ) -> Result<Option<bool>, HubError> {
        let conn = self.lock();
        let changed = store::set_established(&conn, library, establish, now)?;
        if changed == Some(true) {
            let (action, kind) = if establish {
                ("establish", "established")
            } else {
                ("unestablish", "unestablished")
            };
            let entry = operator::Action {
                action,
                library: Some(library),
                reason,
                ..Default::default()
            };
            operator::log(&conn, &entry, now)?;
            operator::add_notice(&conn, library, kind, None, "", reason, now)?;
        }
        Ok(changed)
    }

    /// Removes the keys and card of the library `library` (it lost its keys, S35), with
    /// an operator log entry and a notice to the library. `None`: no such library;
    /// `Some(false)`: it has no keys.
    pub fn reset_library_keys(
        &self,
        library: i64,
        reason: &str,
        now: i64,
    ) -> Result<Option<bool>, HubError> {
        let mut conn = self.lock();
        let reset = library_keys::reset(&mut conn, library)?;
        if reset == Some(true) {
            let entry = operator::Action {
                action: "reset-keys",
                library: Some(library),
                reason,
                ..Default::default()
            };
            operator::log(&conn, &entry, now)?;
            operator::add_notice(&conn, library, "keys_reset", None, "", reason, now)?;
            tracing::info!(library, "library keys reset by the operator");
        }
        Ok(reset)
    }

    /// Deletes the library with the internal id `library` and everything it stores;
    /// returns whether it existed.
    pub fn delete_library(&self, library: i64, now: i64) -> Result<bool, HubError> {
        let Some(ids) = store::delete_library(&mut self.lock(), library, now)? else {
            return Ok(false);
        };
        self.remove_blobs(&ids);
        tracing::info!(library, "library deleted");
        Ok(true)
    }

    /// The library `library` as [`libraries`](Self::libraries) lists it.
    pub fn library(&self, library: i64) -> Result<Option<LibrarySummary>, HubError> {
        store::library_summary(&self.lock(), &self.config().libraries, library)
    }

    /// The own quotas of the library `library` (`None`: no such library).
    pub fn library_quotas(&self, library: i64) -> Result<Option<LibraryQuotas>, HubError> {
        store::library_quotas(&self.lock(), library)
    }

    /// Sets the own quotas of the library `library`; returns whether it exists.
    pub fn set_library_quotas(
        &self,
        library: i64,
        quotas: &LibraryQuotas,
    ) -> Result<bool, HubError> {
        store::set_library_quotas(&self.lock(), library, quotas)
    }

    /// The bytes stored for all libraries (blobs and records).
    pub fn total_bytes(&self) -> Result<u64, HubError> {
        store::total_bytes(&self.lock())
    }

    fn remove_blobs(&self, ids: &[PublicationId]) {
        for id in ids {
            if let Err(e) = self.blobs.remove(id) {
                tracing::warn!(error = %e, "cannot remove the blobs of a deleted publication");
            }
        }
    }
}

/// What `shelfgauge hub status` shows: the hub in `dir` (opened as `hub`, its
/// `hub.toml` as on disk) at `now`, with the counters of the serving hub's status row
/// and the warnings of `[watch]`.
pub fn status_report(hub: &Hub, dir: &Path, now: i64) -> Result<StatusReport, HubError> {
    let row = hub.status_row()?;
    let pid = PidLock::serving(dir)?;
    build_report(hub, dir, now, pid, row)
}

/// [`status_report`] with the serving process `pid` and its status `row` given (the
/// serving hub reports on itself for `[watch] status_file`).
fn build_report(
    hub: &Hub,
    dir: &Path,
    now: i64,
    pid: Option<u32>,
    row: Option<operator::StatusRow>,
) -> Result<StatusReport, HubError> {
    let config = hub.config();
    let counts = hub.counts(now)?;
    let age = row.as_ref().map(|row| now - row.written_at);
    let serving = pid.is_some() && age.is_some_and(|age| age <= operator::STATUS_STALE_SECS);
    // The serving hub's own machine limits (found on its start or reload), not those
    // this command finds.
    let own = row.as_ref().filter(|_| serving).map(|row| &row.counters);
    let max = own
        .and_then(|c| c.max_total_bytes)
        .unwrap_or_else(|| config.max_total_bytes());
    let max_held_calls = own
        .and_then(|c| c.max_held_calls)
        .unwrap_or_else(|| config.max_held_calls());
    let storage_percent = (max > 0).then_some(counts.bytes as f64 * 100.0 / max as f64);
    let accepting = max == 0 || counts.bytes < max;
    let mut warnings = config.warnings();
    // The serving hub's own limit (raised at its start), not this command's.
    if let Some(warning) = (row.as_ref().filter(|_| serving))
        .and_then(|row| row.counters.open_files)
        .and_then(|soft| machine::open_files_warning(soft, max_held_calls))
    {
        warnings.push(warning);
    }
    if let Some(shed) = own.map(|c| c.shed_last_hour).filter(|n| *n > 0) {
        warnings.push(format!(
            "the hub shed load {shed} times in the last hour (requests waited for the \
             database over `limits.shed_wait_ms`): it needs a faster server, or fewer \
             libraries"
        ));
    }
    if !serving {
        warnings.push(match (pid, age) {
            (None, _) => "no hub serves this data directory".to_owned(),
            (Some(_), None) => "the hub has not written its status yet".to_owned(),
            (Some(_), Some(age)) => format!("the hub has not written its status for {age} s"),
        });
    }
    if let Some(row) = &row {
        if serving && config_file_hash(dir).is_some_and(|hash| hash[..] != row.config_hash[..]) {
            warnings.push(
                "hub.toml changed since the hub read it: run `shelfgauge hub reload`".to_owned(),
            );
        }
        if serving && row.version != crate::VERSION {
            warnings.push(format!(
                "the hub runs shelfgauge {}, this command is {}",
                row.version,
                crate::VERSION
            ));
        }
        let threshold = config.watch.refusals_per_hour;
        if serving && threshold > 0 && row.counters.refused_last_hour >= u64::from(threshold) {
            warnings.push(format!(
                "{} requests were refused by a limit in the last hour (`watch.refusals_per_hour` = {threshold})",
                row.counters.refused_last_hour
            ));
        }
    }
    if let Some(percent) = storage_percent
        && percent >= f64::from(config.watch.storage_percent)
    {
        warnings.push(format!(
            "the hub stores {percent:.0} % of `limits.max_total_bytes`{}",
            if accepting {
                ""
            } else {
                ": it is full and refuses new data"
            }
        ));
    }
    let mail_paused_until = hub.mail_paused_until(now)?;
    if let Some(until) = mail_paused_until {
        warnings.push(format!(
            "the operator paused all mail on the hub until {} (`shelfgauge hub mail resume` lifts it)",
            operator::time_text(until)
        ));
    }
    warnings.extend(mailbox_warnings(
        &hub.mailboxes()?,
        config.lending.max_mailbox_bytes,
        config.watch.mailbox_percent,
    ));
    for peer in hub.peers()?.iter().filter(|p| p.changed_at.is_some()) {
        warnings.push(format!(
            "the hub {} publishes another key than before, the exchange with it is stopped: \
             ask its operator, then `shelfgauge hub peers forget-key {}`",
            peer.name, peer.name
        ));
    }
    if let Some(own) = config.network_name() {
        let elsewhere = library_keys::cards_elsewhere(&*hub.reader()?, &own)?;
        if elsewhere > 0 {
            warnings.push(format!(
                "{elsewhere} libraries use this hub by another name than {own} \
                 (`network.name`): people of other hubs cannot reach them"
            ));
        }
    }
    let today = hub.status_today(now)?;
    let max_libraries = config.libraries.max_libraries;
    if max_libraries > 0 && counts.libraries >= max_libraries {
        warnings.push(format!(
            "the hub has {} libraries, `libraries.max_libraries` is {max_libraries}: no room for new ones",
            counts.libraries
        ));
    }
    Ok(StatusReport {
        version: crate::VERSION.to_owned(),
        protocol: PROTOCOLS,
        serving,
        pid,
        hub_version: row.as_ref().map(|r| r.version.clone()),
        started_at: row.as_ref().map(|r| r.started_at),
        status_age_secs: age,
        registration: config.libraries.registration.as_str(),
        registration_paused_until: hub.registration_paused_until(now)?,
        mail_paused_until,
        counts,
        today,
        max_libraries,
        max_total_bytes: max,
        storage_percent,
        accepting,
        counters: row.map(|r| r.counters),
        warnings,
    })
}

/// The report of [`status_report`] (`shelfgauge hub status --json` prints it).
#[derive(Debug, Clone, serde::Serialize)]
pub struct StatusReport {
    /// This program's version.
    pub version: String,
    /// The protocols this build speaks.
    pub protocol: crate::publication::format::VersionRange,
    /// Whether a hub serves the data directory and wrote its status lately.
    pub serving: bool,
    /// The serving hub's process id.
    pub pid: Option<u32>,
    /// The version the serving hub runs (from its status row).
    pub hub_version: Option<String>,
    /// When the serving hub started.
    pub started_at: Option<i64>,
    /// How long ago its status row was written, in seconds.
    pub status_age_secs: Option<i64>,
    /// `[libraries] registration`.
    pub registration: &'static str,
    /// Until when the operator paused registration.
    pub registration_paused_until: Option<i64>,
    /// Until when the operator paused all outward mail.
    pub mail_paused_until: Option<i64>,
    /// Libraries, accounts and bytes.
    pub counts: operator::HubCounts,
    /// The outward counters of today, all libraries together (as the serving hub wrote
    /// them last).
    pub today: operator::LibraryDay,
    /// `[libraries] max_libraries` (0 = no limit).
    pub max_libraries: u64,
    /// `[limits] max_total_bytes` (0 = no limit).
    pub max_total_bytes: u64,
    /// The bytes stored as a share of `max_total_bytes`, in percent.
    pub storage_percent: Option<f64>,
    /// Whether the hub accepts new data.
    pub accepting: bool,
    /// The serving hub's counters (held calls, refusals), from its status row.
    pub counters: Option<operator::Counters>,
    /// What needs the operator's attention.
    pub warnings: Vec<String>,
}

/// The most libraries a mailbox warning names one by one.
const MAILBOX_WARNINGS: usize = 5;

/// The `[watch]` warnings about mailboxes holding at least `percent` of `max_bytes`:
/// one per library (by its number), at most [`MAILBOX_WARNINGS`], then one line with
/// the rest's count.
fn mailbox_warnings(
    mailboxes: &BTreeMap<i64, operator::MailboxUse>,
    max_bytes: u64,
    percent: u8,
) -> Vec<String> {
    if max_bytes == 0 {
        return Vec::new();
    }
    let full: Vec<(i64, f64)> = (mailboxes.iter())
        .map(|(library, m)| (*library, m.bytes as f64 * 100.0 / max_bytes as f64))
        .filter(|(_, share)| *share >= f64::from(percent))
        .collect();
    let mut warnings: Vec<String> = (full.iter().take(MAILBOX_WARNINGS))
        .map(|(library, share)| {
            format!(
                "the mailbox of library {library} holds {share:.0} % of `lending.max_mailbox_bytes` (`watch.mailbox_percent` = {percent})"
            )
        })
        .collect();
    if full.len() > MAILBOX_WARNINGS {
        warnings.push(format!(
            "{} more libraries' mailboxes hold {percent} % or more of `lending.max_mailbox_bytes`",
            full.len() - MAILBOX_WARNINGS
        ));
    }
    warnings
}

/// The first line of a `[watch] status_file`.
pub const STATUS_FILE_HEADER: &str = "shelfgauge-hub-watch 1";

/// Writes `report` to `path` for a watch script (replaced at once, readable by all):
/// [`STATUS_FILE_HEADER`], `written_at <unix seconds>`, then one `warning <text>` line
/// per warning. Aggregates only, no library or person.
fn write_status_file(path: &Path, report: &StatusReport, at: i64) -> Result<(), HubError> {
    use std::io::Write as _;
    let mut text = format!("{STATUS_FILE_HEADER}\nwritten_at {at}\n");
    for warning in &report.warnings {
        text.push_str("warning ");
        text.push_str(&warning.replace('\n', " "));
        text.push('\n');
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| crate::Error::io(dir, e))?;
    file.write_all(text.as_bytes())
        .map_err(|e| crate::Error::io(path, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644));
    }
    file.persist(path)
        .map_err(|e| crate::Error::io(path, e.error))?;
    Ok(())
}

/// Reads and validates the `hub.toml` at `path`; also gives the SHA-256 of its text.
fn load_config(path: &Path) -> Result<(HubConfig, [u8; 32]), HubError> {
    let text = std::fs::read_to_string(path).map_err(|e| crate::Error::io(path, e))?;
    let config = HubConfig::from_toml(&text, path)?;
    Ok((config, Sha256::digest(text.as_bytes()).into()))
}

/// The SHA-256 of the `hub.toml` text in the data directory `dir` (`None`: none can be
/// read), to compare with what the serving hub read ([`operator::StatusRow`]).
pub fn config_file_hash(dir: &Path) -> Option<[u8; 32]> {
    let text = std::fs::read(dir.join(CONFIG_FILE)).ok()?;
    Some(Sha256::digest(&text).into())
}

/// Checks the `hub.toml` of the data directory `dir` and its terms file without
/// writing the database (`shelfgauge hub check` without a URL): an error when the hub
/// would refuse to start with them, else the configuration, with its `auto` values
/// found on this machine as a hub started here would (the hard open-files limit, which
/// it raises to; what the database stores, read if it exists), and its
/// [`HubConfig::warnings`].
pub fn check_config(dir: &Path) -> Result<(HubConfig, Vec<String>), HubError> {
    let path = dir.join(CONFIG_FILE);
    if !path.is_file() {
        return Err(HubError::NotAHub(dir.to_owned()));
    }
    let mut config = HubConfig::load(&path)?;
    read_terms(dir, &config.operator.terms_file)?;
    let mut found = machine::Machine::detect(dir);
    if let Some(files) = machine::open_files() {
        found.open_files = Some(files.hard);
    }
    config.resolve(&found, stored_bytes(&dir.join(DATABASE_FILE)));
    let warnings = config.warnings();
    Ok((config, warnings))
}

/// What the hub database at `path` stores, read without writing it; 0 when there is
/// none yet or it cannot be read.
fn stored_bytes(path: &Path) -> u64 {
    if !path.is_file() {
        return 0;
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags)
        .ok()
        .and_then(|conn| store::total_bytes(&conn).ok())
        .unwrap_or(0)
}

/// The lock of a serving hub on its [`LOCK_FILE`], held until dropped (the process
/// ends, so the lock of a hub that died is free), with its process id in [`PID_FILE`].
#[derive(Debug)]
pub struct PidLock(#[allow(dead_code)] std::fs::File);

impl PidLock {
    /// Locks `<dir>/hub.lock` and writes this process's id to `<dir>/hub.pid`;
    /// [`HubError::AlreadyServing`] when another process holds the lock.
    pub fn acquire(dir: &Path) -> Result<Self, HubError> {
        let path = dir.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| crate::Error::io(&path, e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(HubError::AlreadyServing),
            Err(std::fs::TryLockError::Error(e)) => return Err(crate::Error::io(&path, e).into()),
        }
        let pid = dir.join(PID_FILE);
        std::fs::write(&pid, format!("{}\n", std::process::id()))
            .map_err(|e| crate::Error::io(&pid, e))?;
        Ok(Self(file))
    }

    /// The process id of the hub serving `dir`, if one does (its lock is held).
    pub fn serving(dir: &Path) -> Result<Option<u32>, HubError> {
        let path = dir.join(LOCK_FILE);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(crate::Error::io(&path, e).into()),
        };
        match file.try_lock_shared() {
            // Nobody holds it: a hub that ended.
            Ok(()) => return Ok(None),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(crate::Error::io(&path, e).into()),
        }
        let pid = dir.join(PID_FILE);
        let text = std::fs::read_to_string(&pid).map_err(|e| crate::Error::io(&pid, e))?;
        Ok(text.trim().parse().ok())
    }
}

/// The text of the terms file `name` in `dir` (`None`: no name, no file, or only
/// whitespace).
fn read_terms(dir: &Path, name: &str) -> Result<Option<String>, HubError> {
    if name.is_empty() {
        return Ok(None);
    }
    let path = dir.join(name);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(crate::Error::io(&path, e).into()),
    };
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_TERMS_BYTES + 1),
        &mut bytes,
    )
    .map_err(|e| crate::Error::io(&path, e))?;
    if bytes.len() as u64 > MAX_TERMS_BYTES {
        return Err(crate::Error::io(
            &path,
            std::io::Error::other(format!(
                "the terms file is larger than {MAX_TERMS_BYTES} bytes"
            )),
        )
        .into());
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        crate::Error::io(
            &path,
            std::io::Error::other("the terms file is not UTF-8 text"),
        )
    })?;
    let text = text.trim();
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// The operator's notice as read at an instant (`None`: no notice).
type CachedNotice = (std::time::Instant, Option<(String, i64)>);

/// The shared state of the hub's handlers.
#[derive(Clone)]
pub struct HubState(Arc<Inner>);

/// Where requests wait for the database and the blob files (Phase A, decision 4): as
/// async tasks, before a blocking thread is taken.
struct Gates {
    /// One at a time: the writing connection.
    writer: tokio::sync::Semaphore,
    /// As many as the read-only connections.
    readers: tokio::sync::Semaphore,
    /// Blob file reads and writes.
    files: tokio::sync::Semaphore,
}

impl Gates {
    fn new(readers: u32, files: u32) -> Self {
        Self {
            writer: tokio::sync::Semaphore::new(1),
            readers: tokio::sync::Semaphore::new(readers.max(1) as usize),
            files: tokio::sync::Semaphore::new(files.max(1) as usize),
        }
    }
}

struct Inner {
    hub: Hub,
    hosts: HostAllowlist,
    base: String,
    devices: DeviceLimiter,
    public: WindowLimiter,
    new_libraries: WindowLimiter,
    /// Lookups per account and hour, and "no such address" answers per account and
    /// day (V3 Phase 48, by internal account id).
    lookups: WindowLimiter<i64>,
    unknown_lookups: WindowLimiter<i64>,
    /// New access requests per sender account and day, and writes per reply token
    /// (its SHA-256) and day (V3 Phase 49).
    access_requests: WindowLimiter<i64>,
    reply_writes: WindowLimiter<[u8; 32]>,
    /// Letters per sender account and day, per sender library and day (its replies
    /// included), and new correspondents per account and day (V3 Phase 53).
    letters: WindowLimiter<i64>,
    library_letters: WindowLimiter<i64>,
    new_correspondents: WindowLimiter<i64>,
    /// Reads of an audience catalog per read token (its SHA-256) and minute (V3
    /// Phase 51).
    audience_reads: WindowLimiter<[u8; 32]>,
    /// Reads of shared copies per read token hash and minute (V3 Phase 52).
    shared_reads: WindowLimiter<[u8; 32]>,
    logins: LoginLimiter,
    /// The calls to and from other hubs (V3 Phase 58).
    network: network::Network,
    trusted_proxies: Vec<IpRange>,
    /// The `Host` names already logged as refused (`None`: no readable `Host`), at most
    /// [`MAX_LOGGED_HOSTS`].
    refused_hosts: Mutex<HashSet<Option<String>>>,
    /// Whether the hub is below `max_total_bytes`, and when that was checked.
    accepting: Mutex<Option<(std::time::Instant, bool)>>,
    /// When each library's 30 s check last came with `online=1` (Unix seconds, rounded
    /// down to the minute), by internal library id: in memory only, gone at a restart.
    online: Mutex<std::collections::HashMap<i64, i64>>,
    /// The calls held open (long polling).
    held: Arc<held::Held>,
    /// Requests refused by a limit, counted for `hub status`.
    refusals: operator::Refusals,
    /// Each library's outward counters of the day (V3 Phase 56).
    outward: operator::Outward,
    /// The operator's notice for `GET /api/info`, and when it was read (it is set by
    /// another process, `hub notice`).
    notice: Mutex<Option<CachedNotice>>,
    /// When this state was made (the hub started), Unix seconds.
    started_at: i64,
    clock: Clock,
    slow_request: Duration,
    gates: Gates,
    shedder: shed::Shedder,
    /// Reads served by the read-only connections since the start (tests count them).
    reads: std::sync::atomic::AtomicU64,
}

impl fmt::Debug for HubState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubState").finish_non_exhaustive()
    }
}

impl HubState {
    /// The state serving `hub`.
    pub fn new(hub: Hub) -> Self {
        Self::build(hub, Arc::new(crate::annotations::now))
    }

    /// The state with a clock (Unix seconds) instead of the system time, for tests.
    pub fn with_clock(hub: Hub, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self::build(hub, Arc::new(clock))
    }

    fn build(hub: Hub, clock: Clock) -> Self {
        let config = hub.config();
        let hosts = HostAllowlist::new(&config.server.as_server_config());
        let base = match config.server.base_path.as_str() {
            "/" => String::new(),
            path => path.to_owned(),
        };
        let devices = DeviceLimiter::new(config.limits.requests_per_minute);
        let public = WindowLimiter::new(config.limits.public_requests_per_hour, HOUR);
        let new_libraries =
            WindowLimiter::new(config.libraries.new_libraries_per_address_per_day, DAY);
        // Validated with the config.
        let trusted_proxies = (config.server.trusted_proxies.iter())
            .filter_map(|proxy| IpRange::parse(proxy))
            .collect();
        let outward = seeded_outward(&hub, clock());
        let reader_count = hub.reader_count();
        Self(Arc::new(Inner {
            hub,
            hosts,
            base,
            devices,
            public,
            new_libraries,
            lookups: WindowLimiter::new(config.lookup.per_hour, HOUR),
            unknown_lookups: WindowLimiter::new(config.lookup.unknown_per_day, DAY),
            access_requests: WindowLimiter::new(config.lending.access_requests_per_day, DAY),
            reply_writes: WindowLimiter::new(config.lending.reply_writes_per_day, DAY),
            letters: WindowLimiter::new(config.mail.letters_per_day, DAY),
            library_letters: WindowLimiter::new(config.mail.library_letters_per_day, DAY),
            new_correspondents: WindowLimiter::new(config.mail.new_correspondents_per_day, DAY),
            audience_reads: WindowLimiter::new(config.lending.reads_per_minute, MINUTE),
            shared_reads: WindowLimiter::new(config.lending.book_reads_per_minute, MINUTE),
            logins: LoginLimiter::default(),
            network: network::Network::new(&config),
            trusted_proxies,
            refused_hosts: Mutex::new(HashSet::new()),
            accepting: Mutex::new(None),
            online: Mutex::new(std::collections::HashMap::new()),
            held: Arc::new(held::Held::with_caps(
                config.limits.max_held_calls_per_token as usize,
                config.max_held_calls() as usize,
            )),
            refusals: operator::Refusals::default(),
            outward,
            notice: Mutex::new(None),
            started_at: clock(),
            clock,
            slow_request: trace::SLOW_REQUEST,
            shedder: shed::Shedder::default(),
            reads: std::sync::atomic::AtomicU64::new(0),
            gates: Gates::new(reader_count, machine::auto_file_tasks(machine::cpus())),
        }))
    }

    /// The hub.
    pub fn hub(&self) -> &Hub {
        &self.0.hub
    }

    /// The configuration in force.
    pub fn config(&self) -> Arc<HubConfig> {
        self.0.hub.config()
    }

    /// Reloads `hub.toml` ([`Hub::reload`]) and resizes the rate limiters and the
    /// caps of held calls to the new values, keeping their state (the counts, the
    /// calls held now). Logs what changed, what waits for a restart, the warnings,
    /// and the values in force; an invalid file is logged and changes nothing.
    pub fn reload(&self) -> Result<Reloaded, HubError> {
        let reloaded = match self.0.hub.reload() {
            Ok(reloaded) => reloaded,
            Err(e) => {
                tracing::error!(error = %e, "hub.toml was not reloaded; the values in force stay");
                return Err(e);
            }
        };
        let config = self.config();
        let limits = &config.limits;
        self.0.devices.set_rate(limits.requests_per_minute);
        self.0.public.set_limit(limits.public_requests_per_hour);
        (self.0.new_libraries).set_limit(config.libraries.new_libraries_per_address_per_day);
        self.0.lookups.set_limit(config.lookup.per_hour);
        (self.0.unknown_lookups).set_limit(config.lookup.unknown_per_day);
        (self.0.access_requests).set_limit(config.lending.access_requests_per_day);
        (self.0.reply_writes).set_limit(config.lending.reply_writes_per_day);
        (self.0.letters).set_limit(config.mail.letters_per_day);
        (self.0.library_letters).set_limit(config.mail.library_letters_per_day);
        (self.0.new_correspondents).set_limit(config.mail.new_correspondents_per_day);
        (self.0.audience_reads).set_limit(config.lending.reads_per_minute);
        (self.0.shared_reads).set_limit(config.lending.book_reads_per_minute);
        self.0.network.set_limits(&config);
        self.0.held.set_caps(
            limits.max_held_calls_per_token as usize,
            config.max_held_calls() as usize,
        );
        // Found again on the machine: logged each time, so a bigger disk shows.
        tracing::info!(values = %config.machine_line(), "machine limits in force");
        // `accepting` depends on max_total_bytes: check again at the next request; the
        // operator's notice is read again too.
        *self.0.accepting.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.0.notice.lock().unwrap_or_else(|e| e.into_inner()) = None;
        tracing::info!(changed = ?reloaded.changed, "hub.toml reloaded");
        if !reloaded.restart_needed.is_empty() {
            tracing::warn!(
                keys = ?reloaded.restart_needed,
                "these hub.toml values take effect only after a restart"
            );
        }
        for warning in &reloaded.warnings {
            tracing::warn!("{warning}");
        }
        tracing::info!(values = %config.log_line(), "hub settings in force");
        if let Err(e) = self.write_status() {
            tracing::warn!(error = %e, "cannot write the hub's status row");
        }
        Ok(reloaded)
    }

    /// The current time in Unix seconds.
    pub fn now(&self) -> i64 {
        (self.0.clock)()
    }

    /// Notes that `library`'s computer is online now (`show`), or forgets it.
    pub(crate) fn set_online(&self, library: i64, show: bool) {
        let mut online = self.0.online.lock().unwrap_or_else(|e| e.into_inner());
        if show {
            let now = self.now();
            online.insert(library, now - now.rem_euclid(60));
        } else {
            online.remove(&library);
        }
    }

    /// The counters of this hub now (for its status row).
    pub fn counters(&self) -> operator::Counters {
        let (day, refused_today, refused_last_hour) = self.0.refusals.snapshot(self.now());
        let waits = self.0.shedder.stats(self.now());
        operator::Counters {
            held: self.0.held.total() as u64,
            held_over_cap: self.0.held.over_cap(),
            open_files: self.hub().open_files().map(|files| files.soft),
            max_held_calls: Some(self.config().max_held_calls()),
            max_total_bytes: Some(self.config().max_total_bytes()),
            machine: Some(self.config().machine_line()),
            wait_p50_ms: waits.p50_ms,
            wait_p95_ms: waits.p95_ms,
            shed_last_hour: waits.shed_last_hour,
            day,
            refused_today,
            refused_last_hour,
        }
    }

    /// Counts `event` of `library` now (V3 Phase 56).
    pub(crate) fn count_outward(&self, library: i64, event: operator::OutwardEvent) {
        self.0.outward.count(library, event, self.now());
    }

    /// Writes the status row `hub status` reads: the start, version, the `hub.toml`
    /// in force and [`counters`](Self::counters); and the libraries' outward counters
    /// of the day.
    pub fn write_status(&self) -> Result<(), HubError> {
        let row = operator::StatusRow {
            started_at: self.0.started_at,
            written_at: self.now(),
            version: crate::VERSION.to_owned(),
            config_hash: self.hub().config_hash().to_vec(),
            counters: self.counters(),
        };
        let (day, days) = self.0.outward.snapshot(row.written_at);
        if let Err(e) = self.hub().flush_seen() {
            tracing::warn!(error = %e, "cannot write the seen marks (kept for the next minute)");
        }
        if let Err(e) = self.hub().checkpoint() {
            tracing::warn!(error = %e, "cannot checkpoint the database");
        }
        {
            let mut conn = self.hub().lock();
            operator::write_status(&conn, &row)?;
            operator::write_library_days(&mut conn, day, &days)?;
        }
        let file = self.config().watch.status_file.clone();
        if !file.is_empty() {
            let hub = self.hub();
            let at = row.written_at;
            let written = build_report(hub, &hub.dir, at, Some(std::process::id()), Some(row))
                .and_then(|report| write_status_file(Path::new(&file), &report, at));
            if let Err(e) = written {
                tracing::warn!(error = %e, "cannot write `[watch] status_file`");
            }
        }
        Ok(())
    }

    /// Answers every held call now and holds no more: the hub shuts down (so a
    /// restart does not wait for them). [`serve`] calls it when its shutdown signal
    /// comes.
    pub fn close_held(&self) {
        self.0.held.close();
    }

    /// When `library`'s computer was last seen online, if it lets its members know.
    pub(crate) fn online_at(&self, library: i64) -> Option<i64> {
        let online = self.0.online.lock().unwrap_or_else(|e| e.into_inner());
        online.get(&library).copied()
    }

    /// `path` under the configured base path (`/api/info` → `/hub/api/info`).
    pub fn path(&self, path: &str) -> String {
        format!("{}{path}", self.0.base)
    }

    /// The address to show for the listener (the hub is reached through its proxy).
    pub fn display_url(&self) -> String {
        let server = self.config().server.as_server_config();
        crate::web::display_url(&server, &crate::web::Urls::new(&server.base_path))
    }

    /// Whether the hub accepts new data (below `max_total_bytes`); checked at most once
    /// a minute, since `GET /api/info` asks without a token.
    async fn accepting(&self) -> Result<bool, HubError> {
        let max = self.config().max_total_bytes();
        if max == 0 {
            return Ok(true);
        }
        let cached = *self.0.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, accepting)) = cached
            && at.elapsed() < Duration::from_secs(60)
        {
            return Ok(accepting);
        }
        let total = self.db(|conn| store::total_bytes(conn)).await?;
        let accepting = total < max;
        *self.0.accepting.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::time::Instant::now(), accepting));
        Ok(accepting)
    }

    /// The operator's notice, read from the database at most once a minute (since
    /// `GET /api/info` asks without a token).
    async fn hub_notice(&self) -> Result<Option<(String, i64)>, HubError> {
        let cached = self
            .0
            .notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some((at, notice)) = cached
            && at.elapsed() < Duration::from_secs(60)
        {
            return Ok(notice);
        }
        let notice = self.db(|conn| operator::hub_notice(conn)).await?;
        *self.0.notice.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((std::time::Instant::now(), notice.clone()));
        Ok(notice)
    }

    /// Runs `f` with the writing connection on a blocking thread, in the request's
    /// span. The request waits for its turn as a task (the writer's gate), so the
    /// blocking pool holds only work in progress (Phase A, decision 4).
    async fn db<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, HubError> + Send + 'static,
    ) -> Result<T, HubError> {
        let started = std::time::Instant::now();
        let _turn = self.0.gates.writer.acquire().await;
        self.note_db_wait(started.elapsed());
        let state = self.clone();
        let run = in_current_span(move || f(&mut state.0.hub.lock()));
        match tokio::task::spawn_blocking(run).await {
            Ok(result) => result,
            // The panic hook has logged it.
            Err(_) => Err(HubError::Io(std::io::Error::other(
                "a database task failed",
            ))),
        }
    }

    /// The reads served by the read-only connections since the start (Phase A: tests
    /// check that a held call's re-poll with nothing new reads less).
    #[doc(hidden)]
    pub fn reads(&self) -> u64 {
        self.0.reads.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Notes how long a request waited for the database (Phase A, load shedding);
    /// tests give made-up waits.
    #[doc(hidden)]
    pub fn note_db_wait(&self, wait: Duration) {
        let threshold = Duration::from_millis(self.config().limits.shed_wait_ms.into());
        self.0.shedder.note(wait, threshold, self.now());
    }

    /// `Busy` for a read that may be shed while the hub sheds requests (counted).
    pub(crate) fn shed(&self) -> Result<(), HubError> {
        let now = self.now();
        if self.0.shedder.level(now) == shed::Level::Busy {
            self.0.shedder.count(now);
            return Err(HubError::Busy(shed::RETRY_AFTER));
        }
        Ok(())
    }

    /// Runs `f` with a read-only connection on a blocking thread, in the request's
    /// span, beside the writer (Phase A, decision 3): for the requests that only read.
    /// A write in `f` fails (`SQLITE_READONLY`).
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, HubError> + Send + 'static,
    ) -> Result<T, HubError> {
        let started = std::time::Instant::now();
        let _turn = self.0.gates.readers.acquire().await;
        self.note_db_wait(started.elapsed());
        (self.0.reads).fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let state = self.clone();
        let run = in_current_span(move || {
            let conn = state.0.hub.reader()?;
            f(&conn)
        });
        match tokio::task::spawn_blocking(run).await {
            Ok(result) => result,
            // The panic hook has logged it.
            Err(_) => Err(HubError::Io(std::io::Error::other(
                "a database task failed",
            ))),
        }
    }

    /// Runs `f` with the blob store on a blocking thread, in the request's span,
    /// behind a gate of its own: blob files never wait for the database.
    async fn files<T: Send + 'static>(
        &self,
        f: impl FnOnce(&BlobStore) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, HubError> {
        let _turn = self.0.gates.files.acquire().await;
        let state = self.clone();
        let run = in_current_span(move || f(&state.0.hub.blobs));
        match tokio::task::spawn_blocking(run).await {
            Ok(result) => Ok(result?),
            Err(_) => Err(HubError::Io(std::io::Error::other("a blob task failed"))),
        }
    }
}

/// Checks that the hub may listen on its address and port, and listens.
///
/// Any address is allowed: tokens authenticate every request.
pub fn bind(config: &HubConfig) -> Result<std::net::TcpListener, crate::web::WebError> {
    let server = config.server.as_server_config();
    crate::web::bind(&server, crate::web::Auth::Password)
}

/// The most refused `Host` names logged by name; anyone can send any name, so the
/// set of names already logged stays small, and further names are logged at debug
/// level without the name.
const MAX_LOGGED_HOSTS: usize = 32;

/// The characters of a refused `Host` value that are logged and remembered.
const MAX_HOST_LEN: usize = 253;

/// Logs pointers for a hub that runs behind a reverse proxy or tunnel on its own
/// machine: an empty `allowed_hosts` (every request through the proxy would be refused
/// by `Host`) and an empty `trusted_proxies` (all its clients share one budget).
pub fn log_start_hints(config: &HubConfig) {
    let server = &config.server;
    if !server.bind.to_canonical().is_loopback() {
        return;
    }
    if server.allowed_hosts.is_empty() {
        tracing::warn!(
            "the hub answers only to its local address: behind a reverse proxy or ngrok, \
             add its host name to `[server] allowed_hosts` in hub.toml"
        );
    }
    if server.trusted_proxies.is_empty() {
        tracing::info!(
            "`[server] trusted_proxies` is empty: all clients behind a proxy or ngrok on \
             this machine share one request budget; delete the line to trust loopback"
        );
    }
}

/// Middleware: rejects requests whose `Host` is not on the allowlist.
async fn check_host(State(state): State<HubState>, req: Request, next: Next) -> Response {
    let host = request_host(&req);
    match host {
        Some(host) if state.0.hosts.allows(host) => next.run(req).await,
        _ => {
            state.log_refused_host(host);
            (
                StatusCode::FORBIDDEN,
                "403 Forbidden: unknown Host header.\n\nTo reach this hub under another \
                 name (behind a reverse proxy or ngrok), add it to `[server] allowed_hosts` \
                 in hub.toml and restart the hub.\n",
            )
                .into_response()
        }
    }
}

impl HubState {
    /// Logs a request refused by `Host`: a warning with the name (escaped, at most
    /// [`MAX_HOST_LEN`] characters) the first time it is refused, else (and beyond [`MAX_LOGGED_HOSTS`] names) a debug event
    /// without it.
    fn log_refused_host(&self, host: Option<&str>) {
        // A header can be much longer than a host name (253 bytes at most).
        let host = host.map(|host| match host.char_indices().nth(MAX_HOST_LEN) {
            Some((end, _)) => &host[..end],
            None => host,
        });
        let key = host.map(str::to_ascii_lowercase);
        let first = {
            let mut seen = self
                .0
                .refused_hosts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            seen.len() < MAX_LOGGED_HOSTS && seen.insert(key)
        };
        if first {
            tracing::warn!(
                host = ?host,
                "rejected a request with an unknown Host; add the name to \
                 `[server] allowed_hosts` if the hub should answer to it (logged once per name)"
            );
        } else {
            tracing::debug!("rejected a request with an unknown Host");
        }
    }
}

/// The libraries' outward counters of today as `hub`'s database holds them, for a
/// hub starting at `now` (empty when it cannot read them: they are only counts).
fn seeded_outward(hub: &Hub, now: i64) -> operator::Outward {
    let outward = operator::Outward::default();
    let day = now.div_euclid(86_400);
    match operator::library_days(&hub.lock(), day, None) {
        Ok(days) => outward.seed(day, days),
        Err(e) => tracing::warn!(error = %e, "cannot read the libraries' counters of today"),
    }
    outward
}

/// Middleware: counts the answers refused by a limit ([`operator::Refused`]), and
/// for the library the refused request came from ([`operator::RefusedFor`]) when the
/// hub knows it.
async fn count_refusals(State(state): State<HubState>, req: Request, next: Next) -> Response {
    let response = next.run(req).await;
    if let Some(operator::Refused(code)) = response.extensions().get() {
        let now = state.now();
        state.0.refusals.count(code, now);
        if let Some(operator::RefusedFor(library, by)) = response.extensions().get() {
            state.0.outward.refused(*library, *by, code, now);
        }
    }
    response
}

/// Middleware: hardening headers on every response; API answers are never cached.
async fn security_headers(req: Request, next: Next) -> Response {
    let api = req.uri().path().contains("/api/");
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    // `no-referrer`: publication ids are in the paths. Nothing is posted by forms.
    set_hardening_headers(headers, CONTENT_SECURITY_POLICY, "no-referrer");
    if api && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// The JSON 404 for unknown routes.
async fn not_found() -> HubError {
    HubError::NotFound
}

/// Builds the hub app: the API, the reader shell and its assets, behind the request
/// trace, the hardening headers and the `Host` check.
pub fn router(state: HubState) -> Router {
    let app = api::routes(&state)
        .merge(shell::routes(&state))
        .merge(client_log::routes(&state));
    let trace = trace::TraceSettings {
        assets: state.path("/assets/{*path}").into(),
        slow: state.0.slow_request,
    };
    app.fallback(not_found)
        .layer(from_fn_with_state(
            panic_response as fn() -> Response,
            trace::catch_panics_with,
        ))
        .layer(from_fn_with_state(state.clone(), count_refusals))
        .layer(from_fn_with_state(state.clone(), check_host))
        .layer(from_fn(security_headers))
        .layer(from_fn_with_state(trace, trace::trace_requests))
        .with_state(state)
}

/// Serves the hub on `listener` until `shutdown` completes, deleting expired
/// publications and idle libraries and accounts on start and daily, and (on Unix)
/// reloading `hub.toml` on SIGHUP ([`HubState::reload`]). At the shutdown the held
/// calls are answered at once ([`HubState::close_held`]); requests in flight are
/// waited for.
pub async fn serve(
    listener: std::net::TcpListener,
    state: HubState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let expiry = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut daily = tokio::time::interval(Duration::from_secs(86_400));
            loop {
                daily.tick().await;
                let state = state.clone();
                let run = tokio::task::spawn_blocking(move || state.hub().expire(state.now()));
                if let Ok(Err(e)) = run.await {
                    tracing::error!(error = %e, "cannot delete expired publications or libraries");
                }
            }
        })
    };
    let status = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut every =
                tokio::time::interval(Duration::from_secs(operator::STATUS_INTERVAL_SECS));
            loop {
                every.tick().await;
                let state = state.clone();
                let run = tokio::task::spawn_blocking(move || state.write_status());
                if let Ok(Err(e)) = run.await {
                    tracing::warn!(error = %e, "cannot write the hub's status row");
                }
            }
        })
    };
    #[cfg(unix)]
    let reload = {
        let state = state.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut hangup = match signal(SignalKind::hangup()) {
                Ok(hangup) => hangup,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot listen for SIGHUP: `hub reload` will not work");
                    return;
                }
            };
            while hangup.recv().await.is_some() {
                let state = state.clone();
                // Logged by `reload` either way.
                let _ = tokio::task::spawn_blocking(move || state.reload()).await;
            }
        })
    };
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let closing = state.clone();
    let shutdown = async move {
        shutdown.await;
        closing.close_held();
    };
    let result = axum::serve(
        listener,
        router(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await;
    expiry.abort();
    status.abort();
    let flushing = state.clone();
    let flushed = tokio::task::spawn_blocking(move || flushing.hub().flush_seen()).await;
    if let Ok(Err(e)) = flushed {
        tracing::warn!(error = %e, "cannot write the last minute's seen marks");
    }
    #[cfg(unix)]
    reload.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Phase A, decision 10: the writer and every reader carry the hub's settings.
    #[test]
    fn the_database_settings_are_in_force_on_the_writer_and_the_readers() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::with_config(dir.path(), HubConfig::default()).unwrap();
        let tuning = hub.tuning();
        assert!(tuning.cache_bytes >= machine::DB_CACHE_MIN);
        let check = |conn: &Connection, writer: bool| {
            let pragma =
                |name: &str| -> i64 { conn.pragma_query_value(None, name, |r| r.get(0)).unwrap() };
            assert_eq!(pragma("cache_size"), -((tuning.cache_bytes / 1024) as i64));
            // SQLite gives the mapping only up to its own build's maximum.
            assert!(pragma("mmap_size") <= tuning.mmap_bytes as i64);
            assert_eq!(pragma("temp_store"), 2, "MEMORY");
            assert_eq!(
                pragma("wal_autocheckpoint"),
                i64::from(store::WAL_AUTOCHECKPOINT)
            );
            assert_eq!(pragma("query_only"), i64::from(!writer));
        };
        check(&hub.lock(), true);
        let (a, b) = (hub.reader().unwrap(), hub.reader().unwrap());
        check(&a, false);
        check(&b, false);
    }

    /// The minute's checkpoint copies the WAL back on a connection of its own, so
    /// steady writes reuse the WAL instead of growing it.
    #[test]
    fn the_checkpoint_keeps_the_wal_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::with_config(dir.path(), HubConfig::default()).unwrap();
        let wal = dir.path().join(format!("{DATABASE_FILE}-wal"));
        hub.lock()
            .execute_batch("CREATE TABLE filler (n INTEGER PRIMARY KEY, text TEXT)")
            .unwrap();
        let write = || {
            let conn = hub.lock();
            for n in 0..500 {
                conn.execute(
                    "INSERT OR REPLACE INTO filler (n, text) VALUES (?1, ?2)",
                    rusqlite::params![n, "x".repeat(2000)],
                )
                .unwrap();
            }
        };
        write();
        let (busy, frames, copied) = hub.checkpoint().unwrap();
        assert!(!busy);
        assert!(frames > 0 && copied == frames, "{frames} {copied}");
        let after_first = std::fs::metadata(&wal).unwrap().len();
        for _ in 0..5 {
            write();
            hub.checkpoint().unwrap();
        }
        let size = std::fs::metadata(&wal).unwrap().len();
        assert!(size <= after_first * 11 / 10, "{after_first} -> {size}");
    }

    /// Phase A, decision 3: while a request holds the writer, reads (on the
    /// read-only connections) and blob files go on; a write waits for its turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reads_and_files_go_on_while_the_writer_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::with_config(dir.path(), HubConfig::default()).unwrap();
        let state = HubState::new(hub);
        let busy = state.clone();
        let (held, release) = (
            std::sync::Arc::new(std::sync::Barrier::new(2)),
            std::sync::Arc::new(std::sync::Barrier::new(2)),
        );
        let writer = {
            let (held, release) = (held.clone(), release.clone());
            tokio::spawn(async move {
                busy.db(move |conn| {
                    conn.execute_batch("BEGIN IMMEDIATE; UPDATE hub_bytes SET bytes = bytes")?;
                    held.wait();
                    release.wait();
                    conn.execute_batch("COMMIT")?;
                    Ok(())
                })
                .await
            })
        };
        tokio::task::spawn_blocking(move || held.wait())
            .await
            .unwrap();
        let soon = Duration::from_secs(2);
        let read = state.read(store::total_bytes);
        assert_eq!(tokio::time::timeout(soon, read).await.unwrap().unwrap(), 0);
        let files = state.files(|_| Ok(()));
        tokio::time::timeout(soon, files).await.unwrap().unwrap();
        let write = state.db(|conn| store::total_bytes(conn));
        let waited = tokio::time::timeout(Duration::from_millis(200), write).await;
        assert!(waited.is_err(), "a write waits for the busy writer");
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        writer.await.unwrap().unwrap();
        let write = state.db(|conn| store::total_bytes(conn));
        assert_eq!(tokio::time::timeout(soon, write).await.unwrap().unwrap(), 0);
        // The readers refuse writes.
        let refused = state
            .read(|conn| Ok(conn.execute_batch("UPDATE hub_bytes SET bytes = 1")?))
            .await;
        assert!(refused.is_err());
    }

    #[test]
    fn mailbox_warnings_name_a_few_libraries_then_count_the_rest() {
        let used = |bytes| operator::MailboxUse { records: 1, bytes };
        let mut mailboxes: BTreeMap<i64, operator::MailboxUse> =
            (1..=7).map(|library| (library, used(90))).collect();
        mailboxes.insert(8, used(10));
        let warnings = mailbox_warnings(&mailboxes, 100, 80);
        assert_eq!(warnings.len(), MAILBOX_WARNINGS + 1, "{warnings:?}");
        assert!(warnings[0].contains("library 1 holds 90 %"), "{warnings:?}");
        assert!(warnings[5].starts_with("2 more libraries"), "{warnings:?}");
        assert!(mailbox_warnings(&mailboxes, 0, 80).is_empty(), "no limit");
        assert!(mailbox_warnings(&mailboxes, 100, 95).is_empty());
    }
}
