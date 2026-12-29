//! The instance's side of the hub (`docs/ARCHITECTURE.md`, "V2: hub"): the library on
//! its hub, its members' accounts, publications and sync records.
//!
//! [`HubUrl`] checks a hub's address (HTTPS, plain HTTP only on loopback);
//! [`HubClient`] calls its API with blocking HTTP (`ureq` with rustls and the
//! platform's trust store; call it on a blocking thread) with the library's token,
//! which names a member's account when it syncs one; [`keys`] holds the keys and the
//! record crypto; [`store`] the hub tables of `userdata.sqlite`.
//!
//! Never logged: tokens, pairing and invite secrets, invite links, account and
//! library keys, book keys, passwords and the keys derived from them, addresses and
//! handles, public ids and publication ids (also not inside URLs: client errors never
//! carry the request URL).

pub mod access;
pub mod audience;
pub mod auto_letters;
pub mod backup;
pub mod book_file;
pub mod catalog;
pub mod catalog_sync;
pub mod elsewhere;
pub mod keys;
pub mod letters;
pub mod library_keys;
pub mod mailbox;
pub mod merge;
pub mod presence;
pub mod records;
pub mod requests;
pub mod sharing;
pub mod showcase;
pub mod store;
pub mod sync;
pub mod vault;

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::hub::{AccountId, LibraryLimits, Secret};
use crate::publication::format::{BlobPath, PublicationId, VersionRange};
use keys::AccountKey;
use shelfgauge_core::catalog::{CatalogPath, Scope, ScopedPath};

/// A hub's base URL: `https://host[:port][/path]`, or `http://` for a loopback host;
/// lowercase scheme and host, no trailing slash, no query, fragment or user info.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::HubUrl;
///
/// let url = HubUrl::parse(" HTTPS://Hub.Example.org/sg/ ").unwrap();
/// assert_eq!(url.to_string(), "https://hub.example.org/sg");
/// assert_eq!(url.base_path(), "/sg");
/// assert_eq!(HubUrl::parse("https://hub.example.org").unwrap().base_path(), "");
/// assert!(HubUrl::parse("http://127.0.0.1:8743").is_ok());
/// assert!(HubUrl::parse("http://hub.example.org").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubUrl(String);

/// Why a hub URL was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HubUrlError(&'static str);

impl HubUrl {
    /// Checks and normalizes `text`.
    pub fn parse(text: &str) -> Result<Self, HubUrlError> {
        let text = text.trim();
        let (scheme, rest) = text
            .split_once("://")
            .ok_or(HubUrlError("must start with https://"))?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "https" && scheme != "http" {
            return Err(HubUrlError("must start with https://"));
        }
        if rest.contains(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '\\')
        }) {
            return Err(HubUrlError(
                "must be a plain address without spaces, ?, #, @ or \\",
            ));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let authority = authority.to_ascii_lowercase();
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (host, after) = inner
                .split_once(']')
                .ok_or(HubUrlError("has an invalid host"))?;
            let port = match after {
                "" => None,
                p => Some(
                    p.strip_prefix(':')
                        .ok_or(HubUrlError("has an invalid host"))?,
                ),
            };
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(HubUrlError("has an invalid host"));
            }
            (host, port)
        } else {
            match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority.as_str(), None),
            }
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        {
            return Err(HubUrlError("has an invalid host"));
        }
        if let Some(port) = port
            && !port.parse::<u16>().is_ok_and(|p| p > 0)
        {
            return Err(HubUrlError("has an invalid port"));
        }
        if scheme == "http" && !is_loopback(host) {
            return Err(HubUrlError(
                "must use https:// (http:// only for 127.0.0.1, ::1 or localhost)",
            ));
        }
        let path = crate::config::normalize_base_path(path)
            .map_err(|_| HubUrlError("has an invalid path"))?;
        let path = if path == "/" { "" } else { path.as_str() };
        Ok(Self(format!("{scheme}://{authority}{path}")))
    }

    /// The hub's name in addresses: the URL's host and port (`hub.shelfgauge.org`,
    /// `127.0.0.1:8743`), as the right part of `name.library@hub`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub_client::HubUrl;
    ///
    /// let url = HubUrl::parse("https://Hub.Shelfgauge.org/hub").unwrap();
    /// assert_eq!(url.address_host(), "hub.shelfgauge.org");
    /// ```
    pub fn address_host(&self) -> &str {
        let after_scheme = self.0.find("://").map_or(0, |i| i + 3);
        let rest = &self.0[after_scheme..];
        rest.find('/').map_or(rest, |i| &rest[..i])
    }

    /// The full address of the person `name` of the library `handle` on this hub,
    /// `name.handle@hub` (what they sign in with and pass on).
    pub fn address_of(&self, name: &str, handle: &str) -> String {
        format!(
            "{}@{}",
            shelfgauge_core::address::account_key(name, handle),
            self.address_host()
        )
    }

    /// The path part of the URL: `""` or `/a/b` (the hub's `base_path`).
    pub fn base_path(&self) -> &str {
        let after_scheme = self.0.find("://").map_or(0, |i| i + 3);
        self.0[after_scheme..]
            .find('/')
            .map_or("", |i| &self.0[after_scheme + i..])
    }

    /// The URL of `path` below the hub's base (`/sw.js`).
    pub fn page(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }

    /// The URL of the API route `route` (without `/api/`).
    pub fn api(&self, route: &str) -> String {
        format!("{}/api/{route}", self.0)
    }

    /// The link of a publication: it opens on the devices of the library's members.
    pub fn book_link(&self, id: &PublicationId) -> String {
        format!("{}/r/{id}", self.0)
    }

    /// The pairing link of a device: the secret and the one-time key that opens the
    /// pairing's payload (the account's key slots, kept sealed on the hub) travel in
    /// the fragment, which browsers never send to a server.
    pub fn pair_link(&self, pairing: &Pairing) -> String {
        format!(
            "{}/pair#{}.{}",
            self.0,
            pairing.secret.as_str(),
            pairing.one_time.to_text()
        )
    }

    /// The link of a publication that also pairs the owner's phone: the book link
    /// with the pairing secret and one-time key in the fragment
    /// (`#pair=<secret>.<one-time key>`); a phone already signed in to the library
    /// just opens the book.
    pub fn book_pair_link(&self, id: &PublicationId, pairing: &Pairing) -> String {
        format!(
            "{}/r/{id}#pair={}.{}",
            self.0,
            pairing.secret.as_str(),
            pairing.one_time.to_text()
        )
    }

    /// The link of a member invite: the secret and the one-time key that opens its
    /// payload, in the fragment.
    pub fn invite_link(&self, secret: &Secret, one_time: &AccountKey) -> String {
        format!(
            "{}/invite#{}.{}",
            self.0,
            secret.as_str(),
            one_time.to_text()
        )
    }
}

impl fmt::Display for HubUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether `host` (lowercase, IPv6 without brackets) is this computer.
fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A failed hub call. The messages never contain the request URL or a secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    /// The hub could not be reached (DNS, connection, TLS, timeout).
    #[error("the hub cannot be reached: {0}")]
    Unreachable(String),
    /// The hub answered with an error.
    #[error("the hub refused the request: {message}")]
    Hub {
        /// Seconds the hub asks to wait (`Retry-After`), if it says.
        retry_after: Option<u64>,
        /// The HTTP status.
        status: u16,
        /// The hub's error code (`invite_required`, `quota_exceeded`, …).
        code: String,
        /// The hub's message.
        message: String,
    },
    /// The answer is not what the API promises (not a shelfgauge hub?).
    #[error("the hub's answer is not understood (is this a shelfgauge hub?)")]
    BadAnswer,
    /// No random numbers.
    #[error("no random numbers available: {0}")]
    Random(String),
}

impl ClientError {
    /// The hub's error code, if the hub answered with one.
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Hub { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The HTTP status, if the hub answered with an error.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Hub { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Whether the call failed only for the person it was about: their hub, another one
    /// than ours, does not answer or exchanges nothing with ours (V3 Phase 58). It says
    /// nothing about the person's tokens, and calls about others go on.
    pub fn is_other_hub(&self) -> bool {
        self.status() == Some(424) || matches!(self.code(), Some("hub_denied" | "hub_key_changed"))
    }

    /// The seconds to wait when the hub sheds load (`503 busy`, Phase A): a quiet
    /// retry after them, not a failure to count; `None` for any other error.
    pub fn busy_after(&self) -> Option<u64> {
        match self {
            Self::Hub {
                status: 503,
                code,
                retry_after,
                ..
            } if code == "busy" => Some(retry_after.unwrap_or(5).max(1)),
            _ => None,
        }
    }

    /// Whether the token is no longer valid (the library or account is gone).
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Hub { status: 401, .. })
    }

    /// A short text for the person, without technical detail where there is a plainer
    /// one.
    pub fn user_text(&self) -> String {
        match self.code() {
            Some("invite_required") => {
                "The hub needs a valid invite code to add a library (its operator creates \
                 one with shelfgauge hub invite)."
                    .to_owned()
            }
            Some("handle_taken") => {
                "This name, or one that looks like it, is taken on the hub; choose another \
                 one."
                    .to_owned()
            }
            Some("handle_held") => {
                "The library is in use on the hub: its handle can no longer be changed.".to_owned()
            }
            Some("registration_closed") => {
                "This hub creates no new libraries (its operator closed registration).".to_owned()
            }
            Some("registration_paused") => {
                "This hub creates no new libraries for now; try again later.".to_owned()
            }
            Some("registration_denied") => {
                "This hub creates no libraries from this network.".to_owned()
            }
            Some("invalid_proof") => {
                "The hub refused the proof of work (it took too long?); try again.".to_owned()
            }
            Some("invite_limit") => {
                "The library created as many invites today as its hub allows; try again \
                 tomorrow."
                    .to_owned()
            }
            Some("name_taken") => {
                "This name is taken in the library, or was until not long ago; choose \
                 another one."
                    .to_owned()
            }
            Some("invalid_secret") => "The code is not valid (wrong, used or expired).".to_owned(),
            Some("quota_exceeded") => format!("The hub refused: {}.", self.hub_message()),
            Some("rate_limited") => "The hub is busy; try again later.".to_owned(),
            Some("hub_full") => {
                "The hub is full and takes no new books or marks for now; try again later."
                    .to_owned()
            }
            Some("library_limit") => {
                "This hub adds only a few libraries a day from one address; try again \
                 tomorrow."
                    .to_owned()
            }
            Some("suspended") => {
                "The hub's operator suspended this library or account: it can only read for \
                 now (Settings → Hub tells why)."
                    .to_owned()
            }
            Some("unauthorized") => {
                "The hub no longer knows this library (it was deleted there, or it expired)."
                    .to_owned()
            }
            _ => self.to_string(),
        }
    }

    fn hub_message(&self) -> &str {
        match self {
            Self::Hub { message, .. } => message,
            _ => "",
        }
    }
}

impl From<getrandom::Error> for ClientError {
    fn from(e: getrandom::Error) -> Self {
        Self::Random(e.to_string())
    }
}

/// Maps a transport error to [`ClientError::Unreachable`] without the URL.
fn transport(e: ureq::Error) -> ClientError {
    let text = match e {
        ureq::Error::Timeout(_) => "no answer in time".to_owned(),
        ureq::Error::HostNotFound => "host name not found".to_owned(),
        ureq::Error::ConnectionFailed => "connection failed".to_owned(),
        // rustls reports certificate errors as `InvalidData` I/O errors.
        ureq::Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => format!("TLS: {e}"),
        ureq::Error::Io(e) => e.kind().to_string(),
        ureq::Error::Tls(text) => format!("TLS: {text}"),
        ureq::Error::Rustls(e) => format!("TLS: {e}"),
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => {
            "the hub redirects (check the URL)".to_owned()
        }
        ureq::Error::BodyExceedsLimit(_) => return ClientError::BadAnswer,
        _ => "request failed".to_owned(),
    };
    ClientError::Unreachable(text)
}

/// `network` of [`HubInfo`]: how other hubs know a hub.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubNetwork {
    /// Its name, the right part of its people's addresses.
    pub name: String,
}

/// What `GET /api/info` says.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubInfo {
    /// Always `shelfgauge-hub`.
    pub service: String,
    /// The hub's program version.
    pub version: String,
    /// The hub protocols the hub accepts (absent before V3, 0.26).
    #[serde(default)]
    pub protocol: Option<VersionRange>,
    /// The publication format versions the hub accepts.
    pub formats: VersionRange,
    /// Whether it takes new data now: it is not full (absent from an older hub).
    #[serde(default)]
    pub accepting: Option<bool>,
    /// `invite` or `open`: whether a library needs a hub invite code.
    pub registration: String,
    /// Size limits.
    pub limits: HubLimits,
    /// The Argon2id parameters for new passwords (absent before 0.21).
    #[serde(default)]
    pub passwords: Option<HubPasswords>,
    /// Who runs the hub (absent before 0.20).
    #[serde(default)]
    pub operator: Option<HubOperator>,
    /// The catalog format versions the hub accepts (absent before 0.22: no catalogs).
    #[serde(default)]
    pub catalog_formats: Option<VersionRange>,
    /// The quotas of a library on the hub (absent before 0.20).
    #[serde(default)]
    pub quotas: Option<HubQuotas>,
    /// The longest hold of a call in seconds (absent before 0.25: the hub answers
    /// at once and ignores `wait`).
    #[serde(default)]
    pub wait_max: Option<u32>,
    /// The operator's message to everyone (`hub notice`), if any.
    #[serde(default)]
    pub notice: Option<HubNotice>,
    /// The hub's name and key for other hubs (absent before V3 Phase 58, and while it
    /// exchanges nothing with them).
    #[serde(default)]
    pub network: Option<HubNetwork>,
    /// The mailbox settings (absent before 0.27: no mailbox).
    #[serde(default)]
    pub lending: Option<HubLending>,
    /// The mail settings (absent before V3 Phase 53: no letters).
    #[serde(default)]
    pub mail: Option<HubMail>,
    /// What a library may do on the hub (absent from an older hub).
    #[serde(default)]
    pub library_limits: Option<LibraryLimits>,
    /// What a new library may do for its first [`HubLimits::probation_days`] (absent: the
    /// same, or an older hub).
    #[serde(default)]
    pub new_library_limits: Option<LibraryLimits>,
}

/// `(major, minor)` of a version text `MAJOR.MINOR.PATCH[+BUILD]`.
pub(crate) fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split(['.', '+', '-']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The refusal of a hub older than this library (its API is another), or of one
/// newer than it works with, if it is: the text to show.
pub fn version_refusal(info: &HubInfo) -> Option<String> {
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

/// The mail settings in [`HubInfo`] (V3 Phase 53).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubMail {
    /// The largest sealed letter in bytes.
    pub max_letter_bytes: u32,
    /// Letters one person may send a day; 0 = no limit.
    pub letters_per_day: u32,
    /// Days a library may reply to a letter it got.
    pub library_reply_days: u32,
    /// People one person may write to for the first time a day; 0 = no limit.
    #[serde(default)]
    pub new_correspondents_per_day: Option<u32>,
    /// The most people in a group conversation.
    #[serde(default)]
    pub group_members: Option<u32>,
}

/// The mailbox settings in [`HubInfo`] (V3 Phase 49).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubLending {
    /// Days an access request waits for its answer.
    pub access_request_days: u32,
    /// The largest mailbox record in bytes.
    pub max_record_bytes: u32,
    /// Whether the hub shares books between libraries (V3 Phase 52; absent before
    /// 0.28: it does not).
    #[serde(default)]
    pub outsiders: bool,
    /// Books one person may ask one library for per day (absent before 0.28).
    #[serde(default)]
    pub book_requests_per_day: Option<u32>,
    /// The most days a shared copy stays (absent before 0.28).
    #[serde(default)]
    pub max_lent_copy_days: Option<u32>,
    /// The most people a library may give access to, 0 = no limit (absent before 0.28).
    #[serde(default)]
    pub max_grants: Option<u32>,
}

/// The operator's message in [`HubInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubNotice {
    /// The text (one paragraph).
    pub text: String,
    /// When it was set (Unix seconds).
    pub at: i64,
}

/// What the hub publishes of the library's keys (`GET /api/library/keys`).
#[derive(Debug, Clone, Deserialize)]
pub struct HubKeys {
    /// The current set, if one was published.
    pub keys: Option<shelfgauge_core::card::KeySet>,
    /// A first set must have a higher generation (after the operator's reset).
    pub floor: u32,
    /// Whether the hub has a card of the library.
    pub card: bool,
}

/// What `GET /api/library/state` says: the library on its hub as the operator sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LibraryState {
    /// Whether the operator suspended the library (it can only read).
    pub suspended: bool,
    /// When its probation ends, while it lasts (V3 Phase 44).
    #[serde(default)]
    pub probation_until: Option<i64>,
    /// When the hub deletes it unless someone signs in or it publishes a book.
    #[serde(default)]
    pub unused_delete_at: Option<i64>,
    /// Whether someone signed in on a device or it published a book (absent before 0.26).
    #[serde(default)]
    pub first_used: Option<bool>,
    /// Whether it is established (absent before 0.26).
    #[serde(default)]
    pub established: Option<bool>,
    /// The days it was online, and how many an established library needs (absent from an
    /// older hub).
    #[serde(default)]
    pub active_days: Option<u32>,
    /// See `active_days`; 0 = none.
    #[serde(default)]
    pub established_active_days: Option<u32>,
    /// What it may do now (V3 Phase 56.11; absent from an older hub).
    #[serde(default)]
    pub limits: Option<LibraryLimits>,
    /// What it may do once it is no longer new, while it is.
    #[serde(default)]
    pub limits_after: Option<LibraryLimits>,
    /// Whether it can no longer change its handle (it was used, V3 Phase 54).
    #[serde(default)]
    pub handle_held: bool,
    /// The names of deleted members nobody gets yet, newest first (empty from an older
    /// hub).
    #[serde(default)]
    pub held_names: Vec<HeldName>,
    /// What it stores.
    pub usage: LibraryUsage,
    /// Its quotas in effect (0 = no limit).
    pub quotas: LibraryQuotaLimits,
    /// What the operator did to it or its accounts, oldest first.
    pub notices: Vec<OperatorNotice>,
    /// Its outward counters of today (V3 Phase 56; empty from an older hub).
    #[serde(default)]
    pub today: crate::hub::operator::LibraryDay,
}

/// A deleted member's name in [`LibraryState`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HeldName {
    /// The name.
    pub name: String,
    /// Until when nobody in the library gets it; `None`: never again.
    pub until: Option<i64>,
}

/// The usage in [`LibraryState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LibraryUsage {
    /// Stored bytes.
    pub bytes: u64,
    /// Publications.
    pub publications: u64,
    /// Accounts, the library's own included.
    pub accounts: u64,
}

/// The quotas in [`LibraryState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LibraryQuotaLimits {
    /// Stored bytes; 0 = no limit.
    pub max_bytes: u64,
    /// Publications; 0 = no limit.
    pub max_publications: u64,
    /// Accounts.
    pub max_accounts: u64,
}

/// An action of the operator in [`LibraryState`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperatorNotice {
    /// Its number.
    pub id: i64,
    /// When (Unix seconds).
    pub at: i64,
    /// `takedown`, `quota`, `suspended`, `resumed`, `account_suspended`,
    /// `account_resumed` or `account_deleted`.
    pub kind: String,
    /// The account's public id, for an action on one account.
    #[serde(default)]
    pub account: Option<String>,
    /// What changed (a publication id, the new quotas).
    #[serde(default)]
    pub detail: String,
    /// The operator's reason.
    #[serde(default)]
    pub reason: String,
}

/// The quotas in [`HubInfo`] (the hub's defaults; the operator may give a library
/// its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct HubQuotas {
    /// The bytes a library may store; 0 = no limit.
    pub max_bytes: u64,
    /// The devices of one account; 0 = no limit.
    #[serde(default)]
    pub max_devices: Option<u64>,
}

/// The operator in [`HubInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubOperator {
    /// Who runs the hub; empty = not said.
    pub name: String,
    /// An e-mail address or URL; empty = none.
    pub contact: String,
    /// Whether the hub has terms of use (at `/terms`).
    pub terms: bool,
    /// The version of the terms (absent before 0.26; empty: none).
    #[serde(default)]
    pub terms_version: String,
}

/// The password parameters in [`HubInfo`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct HubPasswords {
    /// Memory in KiB.
    pub memory_kib: u32,
    /// Iterations.
    pub iterations: u32,
}

/// The limits in [`HubInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HubLimits {
    /// The largest blob.
    pub max_blob_bytes: u64,
    /// The largest record ciphertext.
    pub max_record_bytes: u64,
    /// The most records in one push.
    pub max_sync_records: u64,
    /// Days without opens before a publication is deleted; 0 = never.
    pub publication_expiry_days: u32,
    /// Days after which the hub deletes a library nobody used (no device signed in,
    /// no publication); 0 = never (absent before 0.26).
    #[serde(default)]
    pub unused_library_days: Option<u32>,
    /// Days a library counts as new; 0 = none (absent before 0.26).
    #[serde(default)]
    pub probation_days: Option<u32>,
    /// Days without a request before an account or a library is deleted; 0 = never.
    #[serde(default)]
    pub expiry_days: Option<u32>,
    /// Days an account its admin deleted stays, read only; 0 = gone at once.
    #[serde(default)]
    pub deletion_delay_days: Option<u32>,
    /// Days before a deleted person's name may be taken again; 0 = never.
    #[serde(default)]
    pub name_reuse_days: Option<u32>,
    /// The longest an invite of a member is valid.
    #[serde(default)]
    pub member_invite_max_days: Option<u32>,
}

/// A library just created on the hub.
#[derive(Debug, Clone)]
pub struct CreatedLibrary {
    /// When the hub deletes it unless it is used (V3 Phase 44).
    pub unused_delete_at: Option<i64>,
    /// The library's public id.
    pub library: AccountId,
    /// The library's token.
    pub token: Secret,
    /// The first account's public id, if one was made.
    pub owner: Option<AccountId>,
    /// The library's computer as a device of the first account (V3 Phase 53.4), if
    /// the admin who registers chose it.
    pub device: Option<SignedIn>,
}

/// A device token the hub issued (a sign-in, a pairing, a registration).
#[derive(Debug, Clone)]
pub struct SignedIn {
    /// The account's public id.
    pub account: AccountId,
    /// The device's id.
    pub device: i64,
    /// The device token.
    pub token: Secret,
}

#[derive(Deserialize)]
struct IssuedBody {
    account: String,
    device: i64,
    token: String,
}

impl IssuedBody {
    fn signed_in(self) -> Result<SignedIn, ClientError> {
        Ok(SignedIn {
            account: self.account.parse().map_err(|_| ClientError::BadAnswer)?,
            device: self.device,
            token: Secret::from_text(&self.token),
        })
    }
}

/// The salt and Argon2id parameters of an account's password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prelogin {
    /// The salt.
    pub salt: Vec<u8>,
    /// Argon2id memory in KiB.
    pub memory_kib: u32,
    /// Argon2id iterations.
    pub iterations: u32,
}

/// An account's key bundle as `GET /api/bundle` gives it.
#[derive(Debug, Clone)]
pub struct Bundle {
    /// The password's salt and parameters.
    pub prelogin: Prelogin,
    /// The key slots sealed under the password's wrapping key.
    pub sealed: Vec<u8>,
    /// The bundle's revision.
    pub rev: i64,
    /// The revision of the recovery copy.
    pub recovery_rev: i64,
}

#[derive(Deserialize)]
struct KdfAnswer {
    memory_kib: u32,
    iterations: u32,
}

/// A proof-of-work challenge of a hub for a new library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// As the hub sent it.
    pub text: String,
    /// Its bytes.
    pub bytes: Vec<u8>,
    /// The leading zero bits of each puzzle.
    pub bits: u8,
}

/// The most bits per puzzle a library solves: a hub's highest `registration_pow`
/// with the two added under load (more is a hub's mistake, or worse).
pub const MAX_SOLVED_BITS: u8 = 26;

/// A solved challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    /// The challenge as the hub sent it.
    pub challenge: String,
    /// The nonces, one per puzzle.
    pub nonces: Vec<u64>,
}

impl Challenge {
    /// Solves the challenge on up to `threads` threads (its puzzles shared among
    /// them); `None` above [`MAX_SOLVED_BITS`].
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub_client::Challenge;
    ///
    /// let challenge = Challenge { text: "Y2g".into(), bytes: b"ch".to_vec(), bits: 3 };
    /// let proof = challenge.solve(4).unwrap();
    /// assert!(shelfgauge_core::pow::check(b"ch", &proof.nonces, 3));
    /// ```
    pub fn solve(&self, threads: usize) -> Option<Proof> {
        use shelfgauge_core::pow::{PUZZLES, solve_puzzle};
        if self.bits > MAX_SOLVED_BITS {
            return None;
        }
        let threads = threads.clamp(1, PUZZLES);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let nonces: Vec<std::sync::Mutex<u64>> = (0..PUZZLES).map(|_| Default::default()).collect();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= PUZZLES {
                            break;
                        }
                        let nonce = solve_puzzle(&self.bytes, i as u8, self.bits).unwrap_or(0);
                        *nonces[i].lock().unwrap_or_else(|e| e.into_inner()) = nonce;
                    }
                });
            }
        });
        Some(Proof {
            challenge: self.text.clone(),
            nonces: (nonces.into_iter())
                .map(|n| n.into_inner().unwrap_or_else(|e| e.into_inner()))
                .collect(),
        })
    }
}

/// A pairing secret for the owner's phone.
#[derive(Debug, Clone)]
pub struct Pairing {
    /// The one-time secret.
    pub secret: Secret,
    /// The one-time key the payload is sealed under (only in the link's fragment).
    pub one_time: AccountKey,
    /// When it expires (Unix seconds).
    pub expires_at: i64,
}

/// A member invite just created on the hub.
#[derive(Debug, Clone)]
pub struct CreatedInvite {
    /// Its public id (the account it creates keeps it).
    pub id: AccountId,
    /// The one-time secret, shown once in the link.
    pub secret: Secret,
    /// When it expires (Unix seconds).
    pub expires_at: i64,
}

/// A device of an account as the hub lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The device's id on the hub.
    pub id: i64,
    /// The sealed name, if the device gave one.
    pub name: Option<Vec<u8>>,
    /// When it was added (Unix seconds).
    pub created_at: i64,
    /// When it last called the hub (Unix seconds).
    pub last_seen_at: i64,
}

#[derive(Deserialize)]
struct DeviceBody {
    id: i64,
    name: Option<String>,
    created_at: i64,
    last_seen_at: i64,
}

/// An account of the library as the hub lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// What the store keeps of it.
    pub listed: store::ListedAccount,
    /// Whether it is the owner account.
    pub owner: bool,
    /// Whether it has a password.
    pub has_password: bool,
}

/// A password as the library sends it for the owner account: derived on this
/// computer from the admin's password ([`shelfgauge_core::password`]).
#[derive(Debug, Clone)]
pub struct PasswordUpload<'a> {
    /// The login key.
    pub login_key: &'a [u8; 32],
    /// The salt.
    pub salt: &'a [u8],
    /// Argon2id memory in KiB.
    pub memory_kib: u32,
    /// Argon2id iterations.
    pub iterations: u32,
    /// The account key sealed under the wrapping key.
    pub bundle: &'a [u8],
    /// The personal key generations the bundle holds (V3 Phase 43).
    pub generations: &'a [u32],
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    message: String,
}

/// The time limit of one ordinary call.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The time limit of uploading one blob.
const BLOB_TIMEOUT: Duration = Duration::from_secs(600);

/// How many blobs a publication or a batch of thumbnails uploads at once.
pub const UPLOADS_AT_ONCE: usize = 4;

/// Runs `put` for every item, [`UPLOADS_AT_ONCE`] at a time on scoped threads (a
/// [`HubClient`]'s clones share its connections). The first failure stops the items
/// not started yet and is returned once the ones in flight are done.
///
/// # Examples
///
/// ```
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use shelfgauge::hub_client::upload_at_once;
///
/// let sent = AtomicUsize::new(0);
/// let all: Result<(), ()> = upload_at_once(&[1, 2, 3, 4, 5], |_| {
///     sent.fetch_add(1, Ordering::Relaxed);
///     Ok(())
/// });
/// assert!(all.is_ok());
/// assert_eq!(sent.into_inner(), 5);
/// assert_eq!(upload_at_once(&[1, 2, 3], |&n| if n == 2 { Err(n) } else { Ok(()) }), Err(2));
/// ```
pub fn upload_at_once<T: Sync, E: Send>(
    items: &[T],
    put: impl Fn(&T) -> Result<(), E> + Sync,
) -> Result<(), E> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let failure = std::sync::Mutex::new(None);
    let span = tracing::Span::current();
    std::thread::scope(|scope| {
        for _ in 0..UPLOADS_AT_ONCE.min(items.len()) {
            scope.spawn(|| {
                let _entered = span.enter();
                while !stop.load(Ordering::Relaxed) {
                    let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    if let Err(e) = put(item) {
                        stop.store(true, Ordering::Relaxed);
                        let mut failure = failure.lock().unwrap_or_else(|e| e.into_inner());
                        failure.get_or_insert(e);
                        break;
                    }
                }
            });
        }
    });
    match failure.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The time limit of connecting.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest JSON answer read.
const MAX_ANSWER: u64 = 32 * 1024 * 1024;

/// The answer of [`HubClient::pending_held`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Per account holding request records, the highest sequence number among them.
    pub accounts: Vec<(AccountId, i64)>,
    /// The hub's mark of this answer, passed back as `seen` (absent before 0.25).
    pub mark: Option<String>,
    /// The mailbox's sequence number (absent before 0.27: no mailbox).
    pub mailbox: Option<i64>,
    /// The hub's mark of the library's state (a suspension, the newest notice of the
    /// operator): another one means [`HubClient::library_state`] says something new
    /// (absent before 0.28).
    pub state: Option<String>,
}

/// How old a `GET /api/info` answer the library's round takes
/// ([`HubClient::info_recent`]): under the worker's 30 s tick, so each round reads it
/// at most once and a hub's update is seen at the next.
pub const ROUND_INFO_AGE: std::time::Duration = std::time::Duration::from_secs(20);

/// The library's vault on its hub (`GET /api/library/vault`, V3 Phase 48.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct VaultState {
    /// The vault as the hub holds it; `None` before the library made a recovery code.
    pub vault: Option<VaultInfo>,
    /// A restore from the library's recovery code that waits, if someone started one.
    pub recovery: Option<PendingRecovery>,
}

/// Which secrets a person's account has on the hub, as it tells their device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct AccountSecrets {
    /// Whether it has a password.
    #[serde(default)]
    pub has_password: Option<bool>,
    /// Whether it has a recovery code (`None`: a hub before 0.29 does not say).
    #[serde(default)]
    pub has_recovery: Option<bool>,
}

/// The vault on the hub, without its bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct VaultInfo {
    /// How many times it was written.
    pub rev: i64,
    /// Its size in bytes.
    pub size: u64,
    /// When it was written last (Unix seconds).
    pub updated_at: i64,
}

/// A restore from the library's recovery code that waits for its delay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct PendingRecovery {
    /// When it was started (Unix seconds).
    pub started_at: i64,
    /// When the hub hands the vault and a new token out, unless it is cancelled.
    pub ready_at: i64,
}

/// What a finished restore hands out (`POST /api/library-recovery/finish`).
#[derive(Debug)]
pub struct FinishedRecovery {
    /// The library's public id.
    pub library: AccountId,
    /// Its new token.
    pub token: Secret,
    /// Its vault, sealed under the recovery code.
    pub vault: Vec<u8>,
}

/// The calls made by every [`HubClient`] of this process (V3 S38: a library without a
/// hub makes none, kept by a test).
static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many calls the hub clients of this process have made. For tests.
#[doc(hidden)]
pub fn calls_made() -> u64 {
    CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

/// A blocking client of one hub; the device token is passed per call.
#[derive(Debug, Clone)]
pub struct HubClient {
    url: HubUrl,
    agent: ureq::Agent,
    /// The last `GET /api/info` answer and when it came, shared by the clones
    /// ([`HubClient::info_recent`]).
    info: std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, HubInfo)>>>,
}

impl HubClient {
    /// A client of the hub at `url`.
    pub fn new(url: HubUrl) -> Self {
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            // A redirect to another host would carry the bearer token.
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(CALL_TIMEOUT))
            // The uploads at once, the held check and a call besides.
            .max_idle_connections_per_host(UPLOADS_AT_ONCE + 2)
            .user_agent(format!("shelfgauge/{}", crate::VERSION))
            .build()
            .new_agent();
        Self {
            url,
            agent,
            info: std::sync::Arc::default(),
        }
    }

    /// The agent for one call, counted ([`calls_made`]).
    fn agent(&self) -> &ureq::Agent {
        CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        &self.agent
    }

    /// The hub's URL.
    pub fn url(&self) -> &HubUrl {
        &self.url
    }

    /// `GET /api/info`.
    pub fn info(&self) -> Result<HubInfo, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("info"))
            .call()
            .map_err(transport)?;
        let info: HubInfo = answer(response)?;
        if info.service != "shelfgauge-hub" {
            return Err(ClientError::BadAnswer);
        }
        let mut kept = self.info.lock().unwrap_or_else(|e| e.into_inner());
        *kept = Some((std::time::Instant::now(), info.clone()));
        Ok(info)
    }

    /// `GET /api/info` as answered within `max_age` (by this client or a clone of it),
    /// else asked again (V3 Phase A: the library's round reads it once, not once per
    /// part of the round).
    pub fn info_recent(&self, max_age: std::time::Duration) -> Result<HubInfo, ClientError> {
        let kept = self.info.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match kept {
            Some((at, info)) if at.elapsed() <= max_age => Ok(info),
            _ => self.info(),
        }
    }

    /// `POST /api/libraries`: creates the library `handle` with its owner account
    /// `owner_name` (both normalized).
    pub fn create_library(
        &self,
        invite: Option<&str>,
        handle: &str,
        first: Option<&str>,
        proof: Option<&Proof>,
    ) -> Result<CreatedLibrary, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            library: String,
            token: String,
            owner: Option<String>,
            device: Option<IssuedBody>,
            #[serde(default)]
            unused_delete_at: Option<i64>,
        }
        // V3 Phase 53.4: `first_device` asks for an ordinary member account of the
        // admin who registers, with the computer as its device, or for none.
        let mut body = json!({
            "invite": invite,
            "handle": handle,
            "owner_name": first,
            "first_device": first.is_some(),
        });
        if let Some(proof) = proof {
            body["challenge"] = json!(proof.challenge);
            body["nonces"] = json!(proof.nonces);
        }
        let response = self
            .agent()
            .post(self.url.api("libraries"))
            .send_json(body)
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(CreatedLibrary {
            unused_delete_at: body.unused_delete_at,
            library: body.library.parse().map_err(|_| ClientError::BadAnswer)?,
            token: Secret::from_text(&body.token),
            owner: (body.owner.map(|o| o.parse()))
                .transpose()
                .map_err(|_| ClientError::BadAnswer)?,
            device: body.device.map(IssuedBody::signed_in).transpose()?,
        })
    }

    /// `GET /api/libraries/challenge`: the proof of work a new library needs, if any.
    pub fn registration_challenge(&self) -> Result<Option<Challenge>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            challenge: Option<String>,
            bits: u8,
        }
        let response = self
            .agent()
            .get(self.url.api("libraries/challenge"))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(match body.challenge {
            Some(text) if body.bits > 0 => Some(Challenge {
                bytes: base64::Engine::decode(&URL_SAFE_NO_PAD, &text)
                    .map_err(|_| ClientError::BadAnswer)?,
                text,
                bits: body.bits,
            }),
            _ => None,
        })
    }

    /// `DELETE /api/library`: deletes the library on the hub with every account,
    /// device, publication and record.
    pub fn delete_library(&self, token: &Secret) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api("library"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        empty(response)
    }

    /// `GET /api/library/vault` (V3 Phase 48.1): the library's vault on the hub and a
    /// restore of it from its recovery code that waits.
    pub fn vault_state(&self, token: &Secret) -> Result<VaultState, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("library/vault"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        answer(response)
    }

    /// `PUT /api/library/vault`: the sealed vault if the hub's is still at `rev`;
    /// `login_key` with a new recovery code. Returns the new revision.
    pub fn put_vault(
        &self,
        token: &Secret,
        sealed: &[u8],
        rev: i64,
        login_key: Option<&[u8; 32]>,
    ) -> Result<i64, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            rev: i64,
        }
        let response = self
            .agent()
            .put(self.url.api("library/vault"))
            .header("Authorization", bearer(token))
            .send_json(json!({
                "data": URL_SAFE_NO_PAD.encode(sealed),
                "rev": rev,
                "login_key": login_key.map(|k| URL_SAFE_NO_PAD.encode(k)),
            }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(body.rev)
    }

    /// `DELETE /api/library/recovery`: cancels a restore of the library someone
    /// started with its recovery code.
    pub fn cancel_library_recovery(&self, token: &Secret) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api("library/recovery"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        empty(response)
    }

    /// `POST /api/library-recovery/start`: starts a restore of the library `handle`
    /// with its recovery code's login; when it is ready (Unix seconds).
    pub fn start_library_recovery(
        &self,
        handle: &str,
        login_key: &[u8; 32],
    ) -> Result<i64, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            ready_at: i64,
        }
        let response = self
            .agent()
            .post(self.url.api("library-recovery/start"))
            .send_json(json!({ "handle": handle, "login_key": URL_SAFE_NO_PAD.encode(login_key) }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(body.ready_at)
    }

    /// `POST /api/library-recovery/finish`: once the restore is ready, the library's
    /// public id, its new token and its sealed vault.
    pub fn finish_library_recovery(
        &self,
        handle: &str,
        login_key: &[u8; 32],
    ) -> Result<FinishedRecovery, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            library: String,
            token: String,
            vault: String,
        }
        let response = self
            .agent()
            .post(self.url.api("library-recovery/finish"))
            .send_json(json!({ "handle": handle, "login_key": URL_SAFE_NO_PAD.encode(login_key) }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(FinishedRecovery {
            library: body.library.parse().map_err(|_| ClientError::BadAnswer)?,
            token: Secret::from_text(&body.token),
            vault: URL_SAFE_NO_PAD
                .decode(&body.vault)
                .map_err(|_| ClientError::BadAnswer)?,
        })
    }

    /// `POST /api/recover/open`: the hub's copy of the key slots of the account
    /// `address` (`name.handle`) under its recovery code, for the code's login.
    pub fn recover_open(
        &self,
        address: &str,
        login_key: &[u8; 32],
    ) -> Result<Vec<u8>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            recovery: String,
        }
        let response = self
            .agent()
            .post(self.url.api("recover/open"))
            .send_json(
                json!({ "address": address, "login_key": URL_SAFE_NO_PAD.encode(login_key) }),
            )
            .map_err(transport)?;
        let body: Body = answer(response)?;
        URL_SAFE_NO_PAD
            .decode(&body.recovery)
            .map_err(|_| ClientError::BadAnswer)
    }

    /// `GET /api/library/state`: the library's suspension, usage, quotas and the
    /// operator's notices.
    pub fn library_state(&self, token: &Secret) -> Result<LibraryState, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("library/state"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        answer(response)
    }

    /// `POST /api/library/handle`.
    pub fn set_handle(&self, token: &Secret, handle: &str) -> Result<(), ClientError> {
        let response = self
            .agent()
            .post(self.url.api("library/handle"))
            .header("Authorization", bearer(token))
            .send_json(json!({ "handle": handle }))
            .map_err(transport)?;
        empty(response)
    }

    /// `GET /api/library/keys`: the key set the hub publishes for the library, the
    /// generation a first set must exceed, and whether it has a card.
    pub fn library_keys(&self, token: &Secret) -> Result<HubKeys, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("library/keys"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        answer(response)
    }

    /// `PUT /api/library/keys`: publishes `keys`, with `change` signed by the current
    /// set when the hub has one.
    pub fn put_library_keys(
        &self,
        token: &Secret,
        keys: &shelfgauge_core::card::KeySet,
        change: Option<&shelfgauge_core::card::Signed>,
    ) -> Result<(), ClientError> {
        let mut body = json!({ "keys": keys });
        if let Some(change) = change {
            body["change"] = json!(shelfgauge_core::card::SignedJson::from(change));
        }
        let response = self
            .agent()
            .put(self.url.api("library/keys"))
            .header("Authorization", bearer(token))
            .send_json(body)
            .map_err(transport)?;
        answer::<serde_json::Value>(response).map(|_| ())
    }

    /// `PUT /api/library/card`: publishes the signed card.
    pub fn put_library_card(
        &self,
        token: &Secret,
        card: &shelfgauge_core::card::Signed,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            // This library reads letters (V3 Phase 53): the hub takes letters for it.
            .put(self.url.api("library/card?letters=1"))
            .header("Authorization", bearer(token))
            .send_json(json!(shelfgauge_core::card::SignedJson::from(card)))
            .map_err(transport)?;
        empty(response)
    }

    /// `GET /api/library/accounts`.
    pub fn members(&self, token: &Secret) -> Result<Vec<Member>, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            name: String,
            role: String,
            has_password: bool,
            devices: u32,
            last_seen_at: Option<i64>,
            invite: Option<String>,
            #[serde(default)]
            expires_at: Option<i64>,
            #[serde(default)]
            expiry_warning_at: Option<i64>,
            #[serde(default)]
            delete_at: Option<i64>,
        }
        #[derive(Deserialize)]
        struct Body {
            accounts: Vec<Item>,
        }
        let response = self
            .agent()
            .get(self.url.api("library/accounts"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        body.accounts
            .into_iter()
            .map(|a| {
                let id = |text: &str| text.parse().map_err(|_| ClientError::BadAnswer);
                Ok(Member {
                    listed: store::ListedAccount {
                        id: id(&a.id)?,
                        name: a.name,
                        devices: a.devices,
                        last_seen_at: a.last_seen_at,
                        invite: a.invite.as_deref().map(id).transpose()?,
                        expires_at: a.expires_at,
                        expiry_warning_at: a.expiry_warning_at,
                        delete_at: a.delete_at,
                    },
                    owner: a.role == "owner",
                    has_password: a.has_password,
                })
            })
            .collect()
    }

    /// `DELETE /api/library/accounts/{id}`: the hub deletes the account at the time
    /// answered (read only until then, V3 S5), or at once (`None`); an account the hub
    /// no longer has counts as deleted.
    pub fn delete_member(
        &self,
        token: &Secret,
        id: &AccountId,
    ) -> Result<Option<i64>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            delete_at: Option<i64>,
        }
        let response = self
            .agent()
            .delete(self.url.api(&format!("library/accounts/{id}")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        match answer::<Body>(response) {
            Ok(body) => Ok(body.delete_at),
            Err(ClientError::Hub { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `POST /api/library/accounts/{id}/keep`: cancels the pending deletion of a
    /// member's account.
    pub fn keep_member(&self, token: &Secret, id: &AccountId) -> Result<(), ClientError> {
        let response = self
            .agent()
            .post(self.url.api(&format!("library/accounts/{id}/keep")))
            .header("Authorization", bearer(token))
            .send_empty()
            .map_err(transport)?;
        empty(response)
    }

    /// `POST /api/library/accounts/{id}/restore`: puts a member's personal records
    /// (`(id, sealed bytes)`, at most 500) back from the library's sealed backup;
    /// answers how many. Refused (`409 not_empty`) once a device wrote one.
    pub fn restore_records(
        &self,
        token: &Secret,
        id: &AccountId,
        records: &[(String, Vec<u8>)],
    ) -> Result<usize, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            restored: usize,
        }
        let records: Vec<_> = (records.iter())
            .map(|(id, data)| json!({ "id": id, "data": URL_SAFE_NO_PAD.encode(data) }))
            .collect();
        let response = self
            .agent()
            .post(self.url.api(&format!("library/accounts/{id}/restore")))
            .header("Authorization", bearer(token))
            .send_json(json!({ "records": records }))
            .map_err(transport)?;
        Ok(answer::<Body>(response)?.restored)
    }

    /// `DELETE /api/library/accounts/{id}/devices`: signs every device of an account
    /// out; answers how many.
    pub fn sign_out_member(&self, token: &Secret, id: &AccountId) -> Result<u32, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            removed: u32,
        }
        let response = self
            .agent()
            .delete(self.url.api(&format!("library/accounts/{id}/devices")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        Ok(answer::<Body>(response)?.removed)
    }

    /// `POST /api/library/invites`: a member invite for a new person, or with
    /// `account` a password reset of that member.
    pub fn create_invite(
        &self,
        token: &Secret,
        account: Option<&AccountId>,
        payload: &[u8],
    ) -> Result<CreatedInvite, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            id: String,
            secret: String,
            expires_at: i64,
        }
        let response = self
            .agent()
            .post(self.url.api("library/invites"))
            .header("Authorization", bearer(token))
            .send_json(json!({
                "account": account.map(|a| a.to_string()),
                "payload": URL_SAFE_NO_PAD.encode(payload),
            }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(CreatedInvite {
            id: body.id.parse().map_err(|_| ClientError::BadAnswer)?,
            secret: Secret::from_text(&body.secret),
            expires_at: body.expires_at,
        })
    }

    /// `DELETE /api/library/invites/{id}`; an invite the hub no longer has (spent or
    /// expired) counts as withdrawn.
    pub fn withdraw_invite(&self, token: &Secret, id: &AccountId) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api(&format!("library/invites/{id}")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        match empty(response) {
            Err(ClientError::Hub { status: 404, .. }) => Ok(()),
            other => other,
        }
    }

    /// `PUT /api/library/owner/password`.
    pub fn set_owner_password(
        &self,
        token: &Secret,
        password: &PasswordUpload<'_>,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api("library/owner/password"))
            .header("Authorization", bearer(token))
            .send_json(password_json(password))
            .map_err(transport)?;
        empty(response)
    }

    /// `POST /api/pairings`: a one-time pairing secret for the owner's phone, with
    /// `slots` (the owner's account and personal keys) sealed under a fresh one-time
    /// key as its payload.
    pub fn create_pairing(
        &self,
        token: &Secret,
        slots: &shelfgauge_core::keys::KeySlots,
    ) -> Result<Pairing, ClientError> {
        self.create_pairing_as(token, None, slots)
    }

    /// `POST /api/pairings` with a device token (**Add a device**): `login_key` is the
    /// current password's, asked when the account has one.
    pub fn create_pairing_as(
        &self,
        token: &Secret,
        login_key: Option<&[u8; 32]>,
        slots: &shelfgauge_core::keys::KeySlots,
    ) -> Result<Pairing, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            secret: String,
            expires_at: i64,
        }
        let one_time = AccountKey::generate()?;
        let payload = keys::seal_slots(&one_time, keys::PAIRING_KIND, slots)?;
        let response = self
            .agent()
            .post(self.url.api("pairings"))
            .header("Authorization", bearer(token))
            .send_json(json!({
                "payload": URL_SAFE_NO_PAD.encode(payload),
                "login_key": login_key.map(|k| URL_SAFE_NO_PAD.encode(k)),
            }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(Pairing {
            secret: Secret::from_text(&body.secret),
            one_time,
            expires_at: body.expires_at,
        })
    }

    /// `GET /api/library/owner/devices`: the owner account's devices.
    pub fn owner_devices(&self, token: &Secret) -> Result<Vec<Device>, ClientError> {
        self.device_list(token, "library/owner/devices")
    }

    /// A device list at `path`.
    fn device_list(&self, token: &Secret, path: &str) -> Result<Vec<Device>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            devices: Vec<DeviceBody>,
        }
        let response = self
            .agent()
            .get(self.url.api(path))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        body.devices
            .into_iter()
            .map(|d| {
                let name = d
                    .name
                    .map(|n| URL_SAFE_NO_PAD.decode(n))
                    .transpose()
                    .map_err(|_| ClientError::BadAnswer)?;
                Ok(Device {
                    id: d.id,
                    name,
                    created_at: d.created_at,
                    last_seen_at: d.last_seen_at,
                })
            })
            .collect()
    }

    /// `DELETE /api/library/owner/devices/{id}`.
    pub fn remove_owner_device(&self, token: &Secret, id: i64) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api(&format!("library/owner/devices/{id}")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        empty(response)
    }
    /// `POST /api/prelogin`: the salt and parameters of `address`'s password (a fake
    /// but stable answer for an unknown address).
    pub fn prelogin(&self, address: &str) -> Result<Prelogin, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            salt: String,
            kdf: KdfAnswer,
        }
        let response = self
            .agent()
            .post(self.url.api("prelogin"))
            .send_json(json!({ "address": address }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(Prelogin {
            salt: URL_SAFE_NO_PAD
                .decode(&body.salt)
                .map_err(|_| ClientError::BadAnswer)?,
            memory_kib: body.kdf.memory_kib,
            iterations: body.kdf.iterations,
        })
    }

    /// `POST /api/login`: signs in to `address` with the password's login key as a new
    /// device (`409 device_limit` at the limit).
    pub fn login(&self, address: &str, login_key: &[u8; 32]) -> Result<SignedIn, ClientError> {
        let response = self
            .agent()
            .post(self.url.api("login"))
            .send_json(json!({
                "address": address,
                "login_key": URL_SAFE_NO_PAD.encode(login_key),
            }))
            .map_err(transport)?;
        answer::<IssuedBody>(response)?.signed_in()
    }

    /// `POST /api/pair`: redeems a pairing secret as a new device; answers it with the
    /// payload (the key slots sealed under the link's one-time key).
    pub fn pair(&self, secret: &Secret) -> Result<(SignedIn, Vec<u8>), ClientError> {
        #[derive(Deserialize)]
        struct Body {
            #[serde(flatten)]
            issued: IssuedBody,
            payload: String,
        }
        let response = self
            .agent()
            .post(self.url.api("pair"))
            .send_json(json!({ "secret": secret.as_str() }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        let payload = URL_SAFE_NO_PAD
            .decode(&body.payload)
            .map_err(|_| ClientError::BadAnswer)?;
        Ok((body.issued.signed_in()?, payload))
    }

    /// `GET /api/account` with a device token: which secrets the account has.
    pub fn account_secrets(&self, token: &Secret) -> Result<AccountSecrets, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("account"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        answer(response)
    }

    /// `GET /api/bundle` with a device token: the account's sealed key slots.
    pub fn bundle(&self, token: &Secret) -> Result<Bundle, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            salt: String,
            kdf: KdfAnswer,
            bundle: String,
            rev: i64,
            #[serde(default)]
            recovery_rev: i64,
        }
        let response = self
            .agent()
            .get(self.url.api("bundle"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        let decode = |t: &str| {
            URL_SAFE_NO_PAD
                .decode(t)
                .map_err(|_| ClientError::BadAnswer)
        };
        Ok(Bundle {
            prelogin: Prelogin {
                salt: decode(&body.salt)?,
                memory_kib: body.kdf.memory_kib,
                iterations: body.kdf.iterations,
            },
            sealed: decode(&body.bundle)?,
            rev: body.rev,
            recovery_rev: body.recovery_rev,
        })
    }

    /// `PUT /api/password/first` with a device token: the first password of an
    /// account without one.
    pub fn first_password(
        &self,
        token: &Secret,
        password: &PasswordUpload<'_>,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api("password/first"))
            .header("Authorization", bearer(token))
            .send_json(password_json(password))
            .map_err(transport)?;
        empty(response)
    }

    /// `POST /api/password` with a device token: a new password (the current one's
    /// login key asked) if the bundle is still at `rev`.
    pub fn change_password(
        &self,
        token: &Secret,
        login_key: &[u8; 32],
        password: &PasswordUpload<'_>,
        rev: i64,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .post(self.url.api("password"))
            .header("Authorization", bearer(token))
            .send_json(json!({
                "login_key": URL_SAFE_NO_PAD.encode(login_key),
                "new": password_json(password),
                "rev": rev,
            }))
            .map_err(transport)?;
        empty(response)
    }

    /// `PUT /api/recovery` with a device token: the hub's copy of the account's key
    /// slots `sealed` under a new recovery code with its login key (the current
    /// password's login key when the account has one).
    pub fn set_recovery(
        &self,
        token: &Secret,
        password: Option<&[u8; 32]>,
        login_key: &[u8; 32],
        sealed: &[u8],
        generations: &[u32],
        rev: i64,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api("recovery"))
            .header("Authorization", bearer(token))
            .send_json(json!({
                "password": password.map(|k| URL_SAFE_NO_PAD.encode(k)),
                "recovery": {
                    "login_key": URL_SAFE_NO_PAD.encode(login_key),
                    "sealed": URL_SAFE_NO_PAD.encode(sealed),
                    "generations": generations,
                },
                "rev": rev,
            }))
            .map_err(transport)?;
        empty(response)
    }

    /// `GET /api/devices` with a device token: the account's devices.
    pub fn devices(&self, token: &Secret) -> Result<Vec<Device>, ClientError> {
        self.device_list(token, "devices")
    }

    /// `DELETE /api/devices/{id}` with a device token: its own id signs it out;
    /// another device asks the current password's `login_key` when the account has one.
    pub fn remove_device(
        &self,
        token: &Secret,
        id: i64,
        login_key: Option<&[u8; 32]>,
    ) -> Result<(), ClientError> {
        let request = self
            .agent()
            .delete(self.url.api(&format!("devices/{id}")))
            .header("Authorization", bearer(token));
        let response = match login_key {
            Some(key) => request
                .force_send_body()
                .send_json(json!({ "login_key": URL_SAFE_NO_PAD.encode(key) })),
            None => request.call(),
        }
        .map_err(transport)?;
        empty(response)
    }

    /// `PUT /api/devices/{id}/name` with the device's own token: its name, sealed
    /// under the account key.
    pub fn rename_device(&self, token: &Secret, id: i64, sealed: &[u8]) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api(&format!("devices/{id}/name")))
            .header("Authorization", bearer(token))
            .send_json(json!({ "name": URL_SAFE_NO_PAD.encode(sealed) }))
            .map_err(transport)?;
        empty(response)
    }

    /// `POST /api/library/owner/release`: the library's owner account becomes an
    /// ordinary member account (V3 Phase 53.4).
    pub fn release_owner(&self, token: &Secret) -> Result<(), ClientError> {
        let response = self
            .agent()
            .post(self.url.api("library/owner/release"))
            .header("Authorization", bearer(token))
            .send_empty()
            .map_err(transport)?;
        empty(response)
    }
}

/// A password upload as the hub reads it.
fn password_json(password: &PasswordUpload<'_>) -> serde_json::Value {
    json!({
        "login_key": URL_SAFE_NO_PAD.encode(password.login_key),
        "salt": URL_SAFE_NO_PAD.encode(password.salt),
        "kdf": { "memory_kib": password.memory_kib, "iterations": password.iterations },
        "bundle": URL_SAFE_NO_PAD.encode(password.bundle),
        "generations": password.generations,
    })
}

impl HubClient {
    /// `PUT /api/pub/{id}/{path}`: uploads a sealed blob (the first one creates the
    /// publication).
    pub fn put_blob(
        &self,
        token: &Secret,
        id: &PublicationId,
        path: BlobPath,
        blob: &[u8],
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api(&format!("pub/{id}/{path}")))
            .config()
            .timeout_global(Some(BLOB_TIMEOUT))
            .build()
            .header("Authorization", bearer(token))
            .content_type("application/octet-stream")
            .send(blob)
            .map_err(transport)?;
        empty(response)
    }

    /// `PUT /api/pub/{id}/{path}?share=<days>`: a blob of a copy shared with the
    /// people of other libraries the library granted access (V3 Phase 52), kept
    /// `days` on the hub (at most its `max_lent_copy_days`).
    pub fn put_shared_blob(
        &self,
        token: &Secret,
        id: &PublicationId,
        path: BlobPath,
        blob: &[u8],
        days: u32,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api(&format!("pub/{id}/{path}?share={days}")))
            .config()
            .timeout_global(Some(BLOB_TIMEOUT))
            .build()
            .header("Authorization", bearer(token))
            .content_type("application/octet-stream")
            .send(blob)
            .map_err(transport)?;
        empty(response)
    }

    /// `GET /api/pub`: the library's shared copies (V3 Phase 52) with the time each
    /// goes.
    pub fn shared_publications(
        &self,
        token: &Secret,
    ) -> Result<Vec<(PublicationId, i64)>, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            #[serde(default)]
            shared: bool,
            #[serde(default)]
            expires_at: Option<i64>,
        }
        #[derive(Deserialize)]
        struct Body {
            publications: Vec<Item>,
        }
        let response = self
            .agent()
            .get(self.url.api("pub"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        body.publications
            .into_iter()
            .filter(|p| p.shared)
            .map(|p| {
                let id = p.id.parse().map_err(|_| ClientError::BadAnswer)?;
                Ok((id, p.expires_at.ok_or(ClientError::BadAnswer)?))
            })
            .collect()
    }

    /// `DELETE /api/pub/{id}`; a publication the hub no longer has counts as deleted.
    pub fn delete_publication(
        &self,
        token: &Secret,
        id: &PublicationId,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api(&format!("pub/{id}")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        match empty(response) {
            Err(ClientError::Hub { status: 404, .. }) => Ok(()),
            other => other,
        }
    }

    /// `PUT /api/catalog/{path}`: a sealed blob of the library's catalog (the members'
    /// or, under `a/`, the audience's).
    pub fn put_catalog_blob(
        &self,
        token: &Secret,
        path: impl Into<ScopedPath>,
        blob: &[u8],
    ) -> Result<(), ClientError> {
        let path = path.into();
        let response = self
            .agent()
            .put(self.url.api(&format!("catalog/{path}")))
            .config()
            .timeout_global(Some(BLOB_TIMEOUT))
            .build()
            .header("Authorization", bearer(token))
            .content_type("application/octet-stream")
            .send(blob)
            .map_err(transport)?;
        empty(response)
    }

    /// `DELETE /api/catalog/{path}`; a blob the hub no longer has counts as deleted.
    pub fn delete_catalog_blob(
        &self,
        token: &Secret,
        path: impl Into<ScopedPath>,
    ) -> Result<(), ClientError> {
        let path = path.into();
        let response = self
            .agent()
            .delete(self.url.api(&format!("catalog/{path}")))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        match empty(response) {
            Err(ClientError::Hub { status: 404, .. }) => Ok(()),
            other => other,
        }
    }

    /// `GET /api/catalog`: the paths of the library's members' catalog blobs on the hub
    /// (unknown paths and the audience catalog's are left out).
    pub fn catalog_paths(&self, token: &Secret) -> Result<Vec<CatalogPath>, ClientError> {
        Ok(self
            .scoped_catalog_paths(token)?
            .into_iter()
            .filter(|p| p.scope == Scope::Members)
            .map(|p| p.path)
            .collect())
    }

    /// `GET /api/catalog`: the paths of the library's audience catalog blobs on the hub
    /// (V3 Phase 51), within the audience catalog.
    pub fn audience_paths(&self, token: &Secret) -> Result<Vec<CatalogPath>, ClientError> {
        Ok(self
            .scoped_catalog_paths(token)?
            .into_iter()
            .filter(|p| p.scope == Scope::Audience)
            .map(|p| p.path)
            .collect())
    }

    /// `GET /api/catalog`: the paths of all the library's catalog blobs on the hub.
    fn scoped_catalog_paths(&self, token: &Secret) -> Result<Vec<ScopedPath>, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            path: String,
        }
        #[derive(Deserialize)]
        struct Body {
            blobs: Vec<Item>,
        }
        let response = self
            .agent()
            .get(self.url.api("catalog"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(body
            .blobs
            .into_iter()
            .filter_map(|b| b.path.parse().ok())
            .collect())
    }

    /// `GET /api/library/pending`: per account with request records, the highest
    /// sequence number among them; `online` lets the hub tell the library's devices
    /// that this computer is online now (else the hub forgets it).
    pub fn pending_requests(
        &self,
        token: &Secret,
        online: bool,
    ) -> Result<Vec<(AccountId, i64)>, ClientError> {
        Ok(self.pending_held(token, online, None, 0)?.accounts)
    }

    /// `GET /api/library/pending?wait=N&seen=<mark>`: like
    /// [`pending_requests`](Self::pending_requests), but held by the hub up to `wait`
    /// seconds while its answer's mark is still `seen` (a hub that names `wait_max`
    /// in [`HubInfo`]; an older one answers at once). The call's time limit is above
    /// the hold.
    pub fn pending_held(
        &self,
        token: &Secret,
        online: bool,
        seen: Option<&str>,
        wait: u32,
    ) -> Result<Pending, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            seq: i64,
        }
        #[derive(Deserialize)]
        struct Body {
            accounts: Vec<Item>,
            #[serde(default)]
            mark: Option<String>,
            #[serde(default)]
            mailbox: Option<i64>,
            #[serde(default)]
            state: Option<String>,
        }
        // This library reads letters (V3 Phase 53) and records of other hubs (Phase 58.1):
        // the hub takes them for it.
        let mut query = vec!["letters=1".to_owned(), "remote=1".to_owned()];
        if online {
            query.push("online=1".to_owned());
        }
        if let Some(seen) = seen.filter(|_| wait > 0) {
            query.push(format!("wait={wait}"));
            // The hub's own hex mark; anything else would only never match.
            let seen: String = seen.chars().filter(char::is_ascii_hexdigit).collect();
            query.push(format!("seen={seen}"));
        }
        let path = match query.is_empty() {
            true => "library/pending".to_owned(),
            false => format!("library/pending?{}", query.join("&")),
        };
        let response = self
            .agent()
            .get(self.url.api(&path))
            .config()
            .timeout_global(Some(CALL_TIMEOUT + Duration::from_secs(wait.into())))
            .build()
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        let accounts = (body.accounts.into_iter())
            .map(|a| Ok((a.id.parse().map_err(|_| ClientError::BadAnswer)?, a.seq)))
            .collect::<Result<_, ClientError>>()?;
        Ok(Pending {
            accounts,
            mark: body.mark,
            mailbox: body.mailbox,
            state: body.state,
        })
    }

    /// `GET /api/pub`: the ids of the library's publications on the hub.
    pub fn publications(&self, token: &Secret) -> Result<Vec<PublicationId>, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
        }
        #[derive(Deserialize)]
        struct Body {
            publications: Vec<Item>,
        }
        let response = self
            .agent()
            .get(self.url.api("pub"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        body.publications
            .into_iter()
            .map(|p| p.id.parse().map_err(|_| ClientError::BadAnswer))
            .collect()
    }

    /// `POST /api/sync`: pushes records (`data: None` deletes one) of `account` (with
    /// the library's token) or of the token's own account; answers their `seq`s in
    /// order, `None` for one refused by its [`OutRecord::base`].
    pub fn push(
        &self,
        token: &Secret,
        account: Option<&AccountId>,
        records: &[OutRecord],
    ) -> Result<Vec<Option<i64>>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            seqs: Vec<Option<i64>>,
        }
        let sent = records.len();
        let records: Vec<_> = records
            .iter()
            .map(|r| {
                let mut record = json!({
                    "kind": r.kind,
                    "id": r.id,
                    "data": r.data.as_deref().map(|d| URL_SAFE_NO_PAD.encode(d)),
                });
                if let Some(base) = r.base {
                    record["base"] = json!(base);
                }
                record
            })
            .collect();
        let mut request = self
            .agent()
            .post(self.url.api("sync"))
            .header("Authorization", bearer(token));
        if let Some(account) = account {
            request = request.header(crate::hub::ACCOUNT_HEADER, account.to_string());
        }
        let response = request
            .send_json(json!({ "records": records }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        if body.seqs.len() != sent {
            return Err(ClientError::BadAnswer);
        }
        Ok(body.seqs)
    }
}

impl HubClient {
    /// `GET /api/sync?since=N`: one page of records of `account` (with the library's
    /// token) or of the token's own account changed after `since`.
    pub fn pull(
        &self,
        token: &Secret,
        account: Option<&AccountId>,
        since: i64,
    ) -> Result<Pulled, ClientError> {
        #[derive(Deserialize)]
        struct Item {
            kind: String,
            id: String,
            data: Option<String>,
            updated_at: i64,
        }
        #[derive(Deserialize)]
        struct Body {
            records: Vec<Item>,
            seq: i64,
            more: bool,
        }
        let mut request = self
            .agent()
            .get(self.url.api(&format!("sync?since={since}&limit=500")))
            .header("Authorization", bearer(token));
        if let Some(account) = account {
            request = request.header(crate::hub::ACCOUNT_HEADER, account.to_string());
        }
        let response = request.call().map_err(transport)?;
        let body: Body = answer(response)?;
        let records = body
            .records
            .into_iter()
            .map(|r| {
                Ok(InRecord {
                    kind: r.kind,
                    id: r.id,
                    data: r
                        .data
                        .map(|d| URL_SAFE_NO_PAD.decode(d))
                        .transpose()
                        .map_err(|_| ClientError::BadAnswer)?,
                    updated_at: r.updated_at,
                })
            })
            .collect::<Result<_, ClientError>>()?;
        Ok(Pulled {
            records,
            seq: body.seq,
            more: body.more,
        })
    }

    /// `POST /api/library/lookup` (V3 Phase 56.4): the public id on its hub and the handle
    /// of the library at `address`, a handle of this hub or `handle@hub` of another one
    /// (`hub`), with that hub; `None` for a library of this one, also when `hub` is another
    /// of its names. A hub before 0.28 has no such call; one before 0.29, or without exchange,
    /// answers `other_hub`.
    pub fn lookup_library(
        &self,
        token: &Secret,
        address: &str,
        hub: Option<&str>,
    ) -> Result<(AccountId, String, Option<String>), ClientError> {
        #[derive(Deserialize)]
        struct Body {
            library: String,
            handle: String,
            #[serde(default)]
            hub: Option<String>,
        }
        let response = self
            .agent()
            .post(self.url.api("library/lookup"))
            .header("Authorization", bearer(token))
            .send_json(json!({ "address": address, "remote": hub.is_some() }))
            .map_err(transport)?;
        let body: Body = answer(response)?;
        let id = body.library.parse().map_err(|_| ClientError::BadAnswer)?;
        if body.hub.is_some() && body.hub.as_deref() != hub {
            return Err(ClientError::BadAnswer);
        }
        Ok((id, body.handle, body.hub))
    }

    /// `GET /api/library/mailbox`: the library's mailbox records after `since`.
    pub fn mailbox(&self, token: &Secret, since: i64) -> Result<MailboxPage, ClientError> {
        #[derive(Deserialize)]
        struct Key {
            generation: u32,
            public: String,
        }
        #[derive(Deserialize)]
        struct Sender {
            #[serde(default)]
            hub: Option<String>,
            account: String,
            library: String,
            address: String,
            #[serde(default)]
            mail: Option<Key>,
        }
        #[derive(Deserialize)]
        struct Item {
            id: String,
            kind: String,
            data: Option<String>,
            created_at: i64,
            expires_at: i64,
            sender: Option<Sender>,
        }
        #[derive(Deserialize)]
        struct Body {
            records: Vec<Item>,
            seq: i64,
            more: bool,
        }
        let response = self
            .agent()
            .get(
                self.url
                    .api(&format!("library/mailbox?since={since}&limit=500")),
            )
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        let records = (body.records.into_iter())
            .map(|r| {
                let data = (r.data.map(|d| URL_SAFE_NO_PAD.decode(d)).transpose())
                    .map_err(|_| ClientError::BadAnswer)?;
                let sender = match (r.sender, &data) {
                    (Some(s), Some(_)) => Some(MailboxSender {
                        hub: s.hub,
                        account: s.account.parse().map_err(|_| ClientError::BadAnswer)?,
                        library: s.library.parse().map_err(|_| ClientError::BadAnswer)?,
                        address: s.address,
                        mail: match s.mail {
                            Some(k) => Some(MailKeyOf {
                                generation: k.generation,
                                public: key32(&k.public)?,
                            }),
                            None => None,
                        },
                    }),
                    (None, None) => None,
                    _ => return Err(ClientError::BadAnswer),
                };
                Ok(MailboxRecord {
                    id: r.id,
                    kind: r.kind,
                    data,
                    created_at: r.created_at,
                    expires_at: r.expires_at,
                    sender,
                })
            })
            .collect::<Result<_, ClientError>>()?;
        Ok(MailboxPage {
            records,
            seq: body.seq,
            more: body.more,
        })
    }

    /// `POST /api/library/mailbox/delete`: deletes handled records of the mailbox;
    /// how many there were.
    pub fn delete_mailbox(&self, token: &Secret, ids: &[String]) -> Result<u64, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            deleted: u64,
        }
        let response = self
            .agent()
            .post(self.url.api("library/mailbox/delete"))
            .header("Authorization", bearer(token))
            .send_json(json!({ "ids": ids }))
            .map_err(transport)?;
        Ok(answer::<Body>(response)?.deleted)
    }

    /// `POST /api/library/mail` (V3 Phase 53): the library's reply `id` to the person
    /// `to`, answering their mailbox letter `in_reply_to`, sealed with the
    /// library's keys of `from_generation` to the person's mail key of `generation`;
    /// when it was delivered.
    #[allow(clippy::too_many_arguments)]
    pub fn library_reply(
        &self,
        token: &Secret,
        to: Correspondent<'_>,
        in_reply_to: &str,
        id: &str,
        generation: u32,
        from_generation: u32,
        data: &[u8],
    ) -> Result<i64, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            delivered_at: i64,
        }
        let response = self
            .agent()
            .post(self.url.api("library/mail"))
            .header("Authorization", bearer(token))
            .send_json(to.named(json!({
                "in_reply_to": in_reply_to, "id": id,
                "generation": generation, "from_generation": from_generation,
                "data": URL_SAFE_NO_PAD.encode(data),
            })))
            .map_err(transport)?;
        Ok(answer::<Body>(response)?.delivered_at)
    }

    /// `POST /api/library/mail/auto` (V3 Phase 55): delivers the automatic letter `data`,
    /// sealed as a [`library_reply`](Self::library_reply), to the person `to`, who wrote
    /// to the library or whose reply token it holds. When it was delivered.
    pub fn library_auto_letter(
        &self,
        token: &Secret,
        to: Correspondent<'_>,
        id: &str,
        generation: u32,
        from_generation: u32,
        data: &[u8],
    ) -> Result<i64, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            delivered_at: i64,
        }
        let response = self
            .agent()
            .post(self.url.api("library/mail/auto"))
            .header("Authorization", bearer(token))
            .send_json(to.named(json!({
                "id": id, "generation": generation,
                "from_generation": from_generation, "data": URL_SAFE_NO_PAD.encode(data),
            })))
            .map_err(transport)?;
        Ok(answer::<Body>(response)?.delivered_at)
    }

    /// `GET /api/library/mail/key/{account}` (V3 Phase 53): the current mail key of the
    /// person `of`, whom the library may write to.
    pub fn library_mail_key(
        &self,
        token: &Secret,
        of: Correspondent<'_>,
    ) -> Result<MailKeyOf, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            generation: u32,
            public: String,
        }
        let path = with_hub(format!("library/mail/key/{}", of.id), of.hub);
        let response = self
            .agent()
            .get(self.url.api(&path))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        Ok(MailKeyOf {
            generation: body.generation,
            public: key32(&body.public)?,
        })
    }

    /// `POST /api/reply` with the reply token `reply` (bearer text): writes the sealed
    /// record `id` into the requester's account (V3 Phase 50: an answer, a message
    /// under the grant key).
    pub fn reply_write(&self, reply: &str, id: &str, data: &[u8]) -> Result<(), ClientError> {
        let response = self
            .agent()
            .post(self.url.api("reply"))
            .header("Authorization", format!("Bearer {reply}"))
            .send_json(json!({ "id": id, "data": URL_SAFE_NO_PAD.encode(data) }))
            .map_err(transport)?;
        answer::<serde_json::Value>(response).map(|_| ())
    }

    /// `GET /api/library/reply-tokens`: the reply tokens given to the library, valid
    /// now, by hash with their expiry.
    pub fn reply_tokens(&self, token: &Secret) -> Result<Vec<GivenToken>, ClientError> {
        let response = self
            .agent()
            .get(self.url.api("library/reply-tokens"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        given_tokens(answer(response)?)
    }

    /// `POST /api/library/reply-tokens/keep`: keeps the tokens `hashes` for the hub's
    /// `grant_reply_days`; those kept, with their new expiry.
    pub fn keep_reply_tokens(
        &self,
        token: &Secret,
        hashes: &[[u8; 32]],
    ) -> Result<Vec<GivenToken>, ClientError> {
        let hashes: Vec<String> = hashes.iter().map(|h| URL_SAFE_NO_PAD.encode(h)).collect();
        let response = self
            .agent()
            .post(self.url.api("library/reply-tokens/keep"))
            .header("Authorization", bearer(token))
            .send_json(json!({ "hashes": hashes }))
            .map_err(transport)?;
        given_tokens(answer(response)?)
    }

    /// `POST /api/library/reply-tokens/release`: gives up the tokens `hashes`.
    pub fn release_reply_tokens(
        &self,
        token: &Secret,
        hashes: &[[u8; 32]],
    ) -> Result<(), ClientError> {
        let hashes: Vec<String> = hashes.iter().map(|h| URL_SAFE_NO_PAD.encode(h)).collect();
        let response = self
            .agent()
            .post(self.url.api("library/reply-tokens/release"))
            .header("Authorization", bearer(token))
            .send_json(json!({ "hashes": hashes }))
            .map_err(transport)?;
        answer::<serde_json::Value>(response).map(|_| ())
    }

    /// `GET /api/library/read-tokens`: the hashes of the library's read tokens.
    pub fn read_tokens(&self, token: &Secret) -> Result<Vec<[u8; 32]>, ClientError> {
        #[derive(Deserialize)]
        struct Body {
            hashes: Vec<String>,
        }
        let response = self
            .agent()
            .get(self.url.api("library/read-tokens"))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        let body: Body = answer(response)?;
        (body.hashes.iter()).map(|h| hash_bytes(h)).collect()
    }

    /// `PUT /api/library/read-tokens/{hash}`: registers a read token by its hash.
    pub fn add_read_token(&self, token: &Secret, hash: &[u8; 32]) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api(&format!(
                "library/read-tokens/{}",
                URL_SAFE_NO_PAD.encode(hash)
            )))
            .header("Authorization", bearer(token))
            .send_empty()
            .map_err(transport)?;
        empty(response)
    }

    /// `DELETE /api/library/read-tokens/{hash}`: deletes a read token (one already
    /// gone is no error).
    pub fn delete_read_token(&self, token: &Secret, hash: &[u8; 32]) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api(&format!(
                "library/read-tokens/{}",
                URL_SAFE_NO_PAD.encode(hash)
            )))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        gone_is_fine(empty(response))
    }

    /// `PUT /api/library/blocks/{account}`: blocks an account of another library.
    /// With `hub` the account is that hub's.
    pub fn block(
        &self,
        token: &Secret,
        account: &AccountId,
        hub: Option<&str>,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .put(self.url.api(&block_path(account, hub)))
            .header("Authorization", bearer(token))
            .send_empty()
            .map_err(transport)?;
        empty(response)
    }

    /// `DELETE /api/library/blocks/{account}`: no longer blocks the account (one not
    /// blocked is no error). With `hub` the account is that hub's.
    pub fn unblock(
        &self,
        token: &Secret,
        account: &AccountId,
        hub: Option<&str>,
    ) -> Result<(), ClientError> {
        let response = self
            .agent()
            .delete(self.url.api(&block_path(account, hub)))
            .header("Authorization", bearer(token))
            .call()
            .map_err(transport)?;
        gone_is_fine(empty(response))
    }
}

/// The route of a block.
fn block_path(account: &AccountId, hub: Option<&str>) -> String {
    with_hub(format!("library/blocks/{account}"), hub)
}

/// `path` about a person of the hub `hub`; its name needs no escaping.
fn with_hub(path: String, hub: Option<&str>) -> String {
    match hub {
        Some(hub) => format!("{path}?hub={hub}"),
        None => path,
    }
}

/// A `404` answer is what was wanted: the thing is gone.
fn gone_is_fine(result: Result<(), ClientError>) -> Result<(), ClientError> {
    match result {
        Err(e) if e.status() == Some(404) => Ok(()),
        other => other,
    }
}

/// A token hash sent as base64url.
fn hash_bytes(text: &str) -> Result<[u8; 32], ClientError> {
    (URL_SAFE_NO_PAD.decode(text).ok())
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or(ClientError::BadAnswer)
}

/// The tokens of an answer `{tokens: [{hash, expires_at}]}`.
fn given_tokens(body: serde_json::Value) -> Result<Vec<GivenToken>, ClientError> {
    #[derive(Deserialize)]
    struct Item {
        hash: String,
        expires_at: i64,
    }
    #[derive(Deserialize)]
    struct Body {
        tokens: Vec<Item>,
    }
    let body: Body = serde_json::from_value(body).map_err(|_| ClientError::BadAnswer)?;
    (body.tokens.iter())
        .map(|t| {
            Ok(GivenToken {
                hash: hash_bytes(&t.hash)?,
                expires_at: t.expires_at,
            })
        })
        .collect()
}

/// A reply token given to the library, as the hub lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GivenToken {
    /// The SHA-256 of the token's bearer text.
    pub hash: [u8; 32],
    /// When it expires on the hub.
    pub expires_at: i64,
}

/// A page of the library's mailbox.
#[derive(Debug, Clone)]
pub struct MailboxPage {
    /// The records in `seq` order.
    pub records: Vec<MailboxRecord>,
    /// The cursor for the next page.
    pub seq: i64,
    /// Whether more records follow.
    pub more: bool,
}

/// The sender of a mailbox record, as the hub stamped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxSender {
    /// Their hub when it is another one: the ids and the address are that hub's.
    pub hub: Option<String>,
    /// The account's public id.
    pub account: AccountId,
    /// Its library's public id.
    pub library: AccountId,
    /// Its address at the pull (`name.handle`).
    pub address: String,
    /// Its mail key at the pull, for a letter (V3 Phase 53).
    pub mail: Option<MailKeyOf>,
}

/// The person a library's letter goes to, as its hub names them.
#[derive(Debug, Clone, Copy)]
pub struct Correspondent<'a> {
    /// Their account's public id.
    pub id: &'a AccountId,
    /// Their hub when it is another one: the id is that hub's.
    pub hub: Option<&'a str>,
}

impl Correspondent<'_> {
    /// `body` with the person in `to`, and their hub in `hub`, if any.
    fn named(&self, mut body: serde_json::Value) -> serde_json::Value {
        body["to"] = json!(self.id.to_string());
        if let Some(hub) = self.hub {
            body["hub"] = json!(hub);
        }
        body
    }
}

/// A person's public mail key as the hub serves it (V3 Phase 53).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailKeyOf {
    /// The generation (the person's personal key's).
    pub generation: u32,
    /// The X25519 public key.
    pub public: [u8; 32],
}

/// A 32-byte key in base64url from the hub.
fn key32(text: &str) -> Result<[u8; 32], ClientError> {
    (URL_SAFE_NO_PAD.decode(text).ok())
        .and_then(|b| b.try_into().ok())
        .ok_or(ClientError::BadAnswer)
}

/// A record of the library's mailbox; a tombstone has no data and no sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxRecord {
    /// The client-made id.
    pub id: String,
    /// The kind.
    pub kind: String,
    /// The sealed record; `None` when it was withdrawn or deleted.
    pub data: Option<Vec<u8>>,
    /// When it was written.
    pub created_at: i64,
    /// When it expires.
    pub expires_at: i64,
    /// Who wrote it.
    pub sender: Option<MailboxSender>,
}

/// A page of pulled records.
#[derive(Debug, Clone)]
pub struct Pulled {
    /// The records in `seq` order.
    pub records: Vec<InRecord>,
    /// The cursor for the next pull.
    pub seq: i64,
    /// Whether more records follow.
    pub more: bool,
}

/// A pulled record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InRecord {
    /// The kind.
    pub kind: String,
    /// The record id.
    pub id: String,
    /// The sealed record; `None` when it was deleted.
    pub data: Option<Vec<u8>>,
    /// When the hub stored this state (the hub's clock, Unix seconds).
    pub updated_at: i64,
}

/// A record to push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutRecord {
    /// `p`, `delivery`, `shelf_release`, `library_key` or a request kind.
    pub kind: &'static str,
    /// The record id.
    pub id: String,
    /// The sealed record; `None` deletes it.
    pub data: Option<Vec<u8>>,
    /// The newest `seq` of the record seen here: the hub refuses the change when it
    /// holds a newer version (V3 Phase 53.6). `None` for a record only this library
    /// writes: applied in any case.
    pub base: Option<i64>,
}

fn bearer(token: &Secret) -> String {
    format!("Bearer {}", token.as_str())
}

/// The error of a non-2xx answer.
fn refused(mut response: ureq::http::Response<ureq::Body>) -> ClientError {
    let status = response.status().as_u16();
    let retry_after = (response.headers().get("retry-after"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if response.status().is_redirection() {
        // Never followed (`max_redirects(0)`): it would carry the bearer token.
        return ClientError::Unreachable(
            "the hub redirects to another address (check the URL)".to_owned(),
        );
    }
    match response
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_json::<ErrorBody>()
    {
        Ok(body) => ClientError::Hub {
            retry_after,
            status,
            code: body.error,
            message: body.message,
        },
        Err(_) => ClientError::Hub {
            retry_after,
            status,
            code: String::new(),
            message: format!("HTTP status {status}"),
        },
    }
}

/// The JSON body of a successful answer.
fn answer<T: DeserializeOwned>(
    mut response: ureq::http::Response<ureq::Body>,
) -> Result<T, ClientError> {
    if !response.status().is_success() {
        return Err(refused(response));
    }
    response
        .body_mut()
        .with_config()
        .limit(MAX_ANSWER)
        .read_json()
        .map_err(|_| ClientError::BadAnswer)
}

/// A successful answer without a body.
fn empty(response: ureq::http::Response<ureq::Body>) -> Result<(), ClientError> {
    if response.status().is_success() {
        Ok(())
    } else {
        Err(refused(response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_call_is_counted_even_one_that_fails() {
        // Nothing listens on port 1 of this computer: the call fails at once.
        let client = HubClient::new(HubUrl::parse("http://127.0.0.1:1").unwrap());
        let before = calls_made();
        assert!(client.info().is_err());
        assert!(calls_made() > before);
    }

    #[test]
    fn hub_error_codes_have_plain_texts() {
        let error = |status: u16, code: &str| ClientError::Hub {
            retry_after: None,
            status,
            code: code.to_owned(),
            message: "the hub is full and accepts no new data for now".to_owned(),
        };
        assert!(
            error(507, "hub_full")
                .user_text()
                .starts_with("The hub is full")
        );
        assert!(error(429, "library_limit").user_text().contains("tomorrow"));
        assert!(error(429, "rate_limited").user_text().contains("busy"));
        assert!(
            error(403, "suspended")
                .user_text()
                .contains("Settings → Hub")
        );
    }

    #[test]
    fn hub_urls_are_normalized() {
        for (text, expected) in [
            ("https://hub.example.org", "https://hub.example.org"),
            (
                "HTTPS://HUB.example.org:8443/",
                "https://hub.example.org:8443",
            ),
            (
                "https://example.org//sg//hub/",
                "https://example.org/sg/hub",
            ),
            ("http://localhost:8743", "http://localhost:8743"),
            ("http://127.0.0.2", "http://127.0.0.2"),
            ("http://[::1]:8743/x", "http://[::1]:8743/x"),
            ("https://[2001:db8::1]", "https://[2001:db8::1]"),
        ] {
            assert_eq!(HubUrl::parse(text).unwrap().to_string(), expected, "{text}");
        }
    }

    #[test]
    fn bad_hub_urls_are_refused() {
        for text in [
            "",
            "hub.example.org",
            "ftp://hub.example.org",
            "http://hub.example.org",
            "http://192.168.1.2:8743",
            "https://user@hub.example.org",
            "https://hub.example.org/?x=1",
            "https://hub.example.org/#frag",
            "https://hub.example.org:0",
            "https://hub.example.org:99999",
            "https://hub.example.org/a/../b",
            "https://hub example.org",
            "https://[::1",
            "https:///path",
            "https://hub.example.org/{x}",
        ] {
            assert!(HubUrl::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn links_are_built_from_the_base() {
        let url = HubUrl::parse("https://example.org/hub").unwrap();
        assert_eq!(url.api("info"), "https://example.org/hub/api/info");
        let pairing = Pairing {
            secret: Secret::from_text("s3cret"),
            one_time: AccountKey::new([0; 32]),
            expires_at: 0,
        };
        assert_eq!(
            url.pair_link(&pairing),
            format!("https://example.org/hub/pair#s3cret.{}", "A".repeat(43))
        );
    }

    /// The HTTPS path against real servers (needs the internet; run with
    /// `--ignored`): a valid certificate passes TLS, bad ones are refused.
    #[test]
    #[ignore = "needs the internet"]
    fn https_certificates_are_checked() {
        let client = HubClient::new(HubUrl::parse("https://example.org").unwrap());
        match client.info() {
            Err(ClientError::BadAnswer | ClientError::Hub { .. }) => {}
            other => panic!("a valid certificate should pass TLS: {other:?}"),
        }
        for host in [
            "https://self-signed.badssl.com",
            "https://expired.badssl.com",
        ] {
            let client = HubClient::new(HubUrl::parse(host).unwrap());
            match client.info() {
                Err(ClientError::Unreachable(text)) if text.starts_with("TLS: invalid peer") => {
                    println!("{host}: {text}");
                }
                other => panic!("{host}: {other:?}"),
            }
        }
    }
}
