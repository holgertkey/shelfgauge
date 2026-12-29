//! The hub's configuration file, `<data>/hub.toml`.
//!
//! Created with [`DEFAULT_HUB_TOML`] when the hub is created. Strict: an unknown key
//! (a typo, or a key of another version) is an error, values are validated, and values
//! that contradict each other are refused (V3 concept S27: every limit is a setting).
//! A hub has no settings page: the file is edited and `shelfgauge hub reload` (SIGHUP)
//! makes the running hub read it again; the keys of [`RESTART_ONLY`] need a restart.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::network::hub_name;
use super::store::MAX_LIBRARY_ACCOUNTS;
use crate::config::{ConfigError, ServerConfig, normalize_base_path};
use crate::error::{Error, Result};

/// The hub's default port (an instance listens on 8742).
pub const DEFAULT_HUB_PORT: u16 = 8743;

/// The default [`LimitsConfig::max_blob_bytes`]: 64 MiB.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// The content of a newly created `hub.toml`; parses to [`HubConfig::default`].
pub const DEFAULT_HUB_TOML: &str = r#"# shelfgauge hub configuration. After editing, `shelfgauge hub reload` makes the running
# hub read it again (the [server] keys and `limits.max_blob_bytes` need a restart);
# `shelfgauge hub check` checks it first. An unknown key is an error.

[server]
# Address to listen on. The hub has no TLS of its own: put it behind a reverse proxy
# with HTTPS (see docs/HUB.md) and keep this on 127.0.0.1 unless the proxy
# runs on another machine.
bind = "127.0.0.1"
# Fixed port; a busy port is an error.
port = 8743
# The names the hub is reached under through the proxy (e.g. "hub.example.org").
allowed_hosts = []
# URL prefix of all routes, when the proxy serves the hub under a path.
base_path = "/"
# Addresses or CIDR ranges of reverse proxies whose X-Forwarded-For names the client
# (the default: a proxy or tunnel agent on this machine, such as Caddy or ngrok). Empty:
# all clients behind a proxy on this machine share one budget of
# `public_requests_per_hour`.
trusted_proxies = ["127.0.0.1", "::1"]
# Read-only database connections serving reads beside the one writer (1 to 32), or
# "auto": twice the CPUs, 2 to 16.
db_readers = "auto"

[libraries]
# Who may create a library on this hub: "invite" (a one-time code from
# `shelfgauge hub invite`), "open" (anyone who reaches the hub) or "closed" (nobody,
# not even with an invite code). Members of a library join by their library admin's
# invites either way.
registration = "invite"
# The most libraries the hub keeps (0 = no limit).
max_libraries = 0
# How long a hub invite code is valid, in days.
invite_days = 7
# With open registration: libraries created per client address (an IPv6 /64) and day
# (0 = no limit). Behind a reverse proxy on another machine, add it to
# `server.trusted_proxies`, or all clients share this budget.
new_libraries_per_address_per_day = 3
# With open registration: the proof of work of a new library, in bits of each of its
# 16 SHA-256 puzzles (0 = none). 18 takes a weak computer about 3 seconds; each bit
# doubles it. One bit more when the last hour's new libraries reached half of
# `new_libraries_per_hour`, two at three quarters.
registration_pow = 18
# With open registration: new libraries per hour on the whole hub (0 = no limit); at
# the limit, registration pauses until the hour's count falls below it.
new_libraries_per_hour = 30
# A new library's probation, in days: smaller quotas, and it sends nothing to other
# libraries (0 = none).
probation_days = 14
# During probation: the most bytes a library stores (0 = only its quota), and the most
# accounts (its own included, pending invites of new people too).
probation_max_bytes = 268435456
probation_max_members = 6
# Invites of new members a library may create per day (UTC), during probation and
# after it (0 = no limit); password resets are not counted.
probation_invites_per_day = 3
invites_per_day = 10
# A library nobody used (no sign-in on a device, no publication) is deleted this many
# days after its creation, and its handle is free again (0 = never).
unused_library_days = 7
# A library is established once it was used, its probation ended and it was online on
# this many different days (0 = at the end of probation): when it is deleted, its
# handle waits `handle_reuse_days`.
established_active_days = 30
# Days before the handle of a deleted established library may be taken again (0 =
# never).
handle_reuse_days = 0
# Days before the name of a deleted person may be given to someone else in the same
# library, and before the handle of a deleted library that was used but not
# established may be taken again (0 = never). Nobody releases them earlier.
name_reuse_days = 180
# A member account none of whose devices made a request for this many days is deleted;
# a library is deleted with everything it stores when neither it nor any device of its
# accounts made a request for this long (0 = never).
expiry_days = 0
# A library admin sees a member's expiry date this many days ahead (with expiry_days).
expiry_warning_days = 30
# A member account the library's admin deleted stays this many days, read only, so the
# person can sign in and export their personal data (0 = deleted at once).
deletion_delay_days = 14
# The longest a library admin's invite of a member is valid, in days.
member_invite_max_days = 7
# The most accounts of a library, its own included (pending invites of new people
# count too): 1 to 64, the profile limit of a library.
max_members = 16
# A library restored from its recovery code gets its keys and a new token only this
# many hours after the restore started; meanwhile the library holding the current
# token sees it and can cancel (0 = at once).
recovery_delay_hours = 72
# The largest sealed vault of a library (what its recovery code restores), in bytes.
max_vault_bytes = 4194304

[operator]
# Shown by the hub's /terms page, GET /api/info and the reader's This device page.
# Who runs this hub (e.g. "Example public hub").
name = ""
# Where to report abuse or ask for a takedown: an e-mail address or an https:// URL.
contact = ""
# Terms of use as plain text, a file in the data directory (served at /terms; a
# missing file means no terms). Blank lines separate paragraphs.
terms_file = "terms.txt"
# The version of the terms (e.g. "2026-11-24"); when it changes, the reader asks its
# people to read them again. Empty: no version.
terms_version = ""

[quotas]
# Per library; 0 = no limit.
# Stored bytes (publication blobs and the sync records of all its accounts).
max_bytes = 0
# Publications.
max_publications = 0
# Per account: signed-in browsers (the library itself is not counted; 0 = no limit).
max_devices = 5

[passwords]
# Argon2id parameters for new and changed hub passwords, derived in the browser. Never
# below the built-in minimum (19456 KiB, 2 iterations), which the reader app enforces.
memory_kib = 19456
iterations = 2

[limits]
# The largest blob (one part or image of a publication) in bytes.
max_blob_bytes = 67108864
# The most bytes the hub stores for all libraries together (0 = no limit); beyond it,
# new books and marks are refused until space is freed. "auto": 70 % of what the data
# directory's disk holds (free space plus what the hub stores), found at the start and
# at `hub reload`.
max_total_bytes = "auto"
# A publication not opened for this many days is deleted (0 = never); the devices
# that have it keep their copies. A few days (3) make the hub a mailbox: a device
# without the book asks its library, which sends it again when its computer is on.
publication_expiry_days = 0
# API requests per minute and device token.
requests_per_minute = 600
# Requests per hour to the routes without a token (sign-in, invites, pairing, new
# libraries), per client address (an IPv6 /64); see `server.trusted_proxies`.
public_requests_per_hour = 60
# Calls held open until something changes (long polling) on the whole hub, and per
# device or library token; a call over a cap is answered at once. "auto": what the
# open-files limit, the memory and the CPUs carry (`shelfgauge hub limits` shows it).
max_held_calls = "auto"
max_held_calls_per_token = 2
# Load shedding, in milliseconds (0 = never): when requests wait longer than this for
# the database, reads of devices and outsiders are answered "busy" with Retry-After
# (never writes, syncs, held calls, a library's own requests or /api/info) until the
# wait has stayed under half of it for 10 s.
shed_wait_ms = 500

[lookup]
# Looking a library up by its address (signed-in devices only): lookups per hour and
# account (0 = no limit)...
per_hour = 60
# ...and answers "no such address" per day and account (0 = no limit), so guessing
# addresses costs an account its budget.
unknown_per_day = 20
# The largest signed library card a library may publish, in bytes (256 to 16384).
max_card_bytes = 2048
# Signed changes of its keys a library keeps on the hub (each a few hundred bytes;
# readers follow them from the keys they pinned); beyond it, Change library keys is
# refused (0 = no limit).
max_key_changes = 100

[lending]
# A library's mailbox (requests from people of other libraries). A request for access
# to a library's catalog stays this many days unanswered, then expires (1 to 365); the
# library keeps the keys it was sealed to as long.
access_request_days = 30
# The largest record in a mailbox or written with a reply token, in bytes (3072 to
# 65536), and the most bytes of one library's mailbox.
max_record_bytes = 4096
max_mailbox_bytes = 1048576
# New access requests per day and sender account (0 = no limit); one open request per
# sender and library in any case.
access_requests_per_day = 10
# Records a library writes into a requester's account with the reply token it was
# given: writes per day and token, and records kept at once per token (0 = no limit).
reply_writes_per_day = 50
reply_records = 20
# Read tokens (one per person granted access) and blocked accounts per library
# (0 = no limit).
max_grants = 500
max_blocks = 1000
# Days a granted person's reply token lives after the library last renewed it (a
# library renews it while online; 60 to 3650).
grant_reply_days = 365
# Reads of a library's catalog for other libraries per read token and minute (the
# catalog's parts and thumbnails; 0 = no limit).
reads_per_minute = 120
# Sharing books with people of other libraries a library granted access (V3 Phase
# 52): off by default. While off, the hub refuses their requests for books and the
# libraries' shared copies, and serves none it still holds. The library that shares
# answers for what it shares (the terms).
outsiders = false
# Books one person may ask one library for per day (1 to 100), and the days an
# unanswered request waits for the library (1 to 30).
book_requests_per_day = 3
book_request_days = 7
# The most days a shared copy stays on the hub from its upload, however often it is
# read (1 to 30); a library may choose fewer.
max_lent_copy_days = 3
# Reads of shared copies per read token and minute (a book's parts and images; 0 = no
# limit).
book_reads_per_minute = 600

[mail]
# Letters between people of this hub (V3 Phase 53). The largest letter as sealed, in
# bytes (1024 to 65536; 16384 holds about 8000 characters of text).
max_letter_bytes = 16384
# Letters per day and sender account, and new correspondents (people outside the
# sender's library it never wrote to) per day and account (0 = no limit).
letters_per_day = 50
new_correspondents_per_day = 20
# Letters per day of all accounts of one library together, its replies included
# (0 = no limit).
library_letters_per_day = 500
# Books before mail: a letter is refused once the recipient's library stores this
# share of its quota, in percent (1 to 100); books may fill the rest.
quota_percent = 90
# How long a library may reply to a letter in its mailbox, in days (1 to 365); each
# new letter of the same person renews it.
library_reply_days = 30
# Accounts a person allows letters from, and accounts a person blocks (0 = no limit).
max_allowed = 500
max_blocks = 200
# Group conversations (V3 Phase 53.1): the most members of a group, its starter
# included (2 to 64; above 20 the invites need a larger max_letter_bytes, 32768 for
# 64), and the groups one account joins (its passes; 0 = no limit).
group_members = 20
groups_per_account = 50

[network]
# Exchange with other hubs, so that their people can find the libraries here and the
# people here theirs: "open" (with every hub not denied by `shelfgauge hub peers deny`),
# "listed" (only with those allowed by `shelfgauge hub peers allow`) or "off".
exchange = "open"
# This hub's name, the right part of its people's addresses (e.g. "hub.example.org").
# Empty: the entry of `server.allowed_hosts` if there is exactly one; else nothing is
# exchanged. Needs `server.base_path = "/"`. Do not change it later: other hubs know
# this one by it.
name = ""
# Hubs that may be on a private address or another port than 443 (a home network, a
# test): called whatever their address is, on this computer over plain HTTP. Every other
# hub is called only over HTTPS at a public address.
private_peers = []
# Requests a day (0 = no limit): of one hub to this one (look-ups, letters and new requests; its
# answers and removals have ten times that, apart), and of one person here to other hubs, or
# the look-ups of one library here (its letters: mail.library_letters_per_day).
requests_per_peer_per_day = 1000
requests_per_account_per_day = 50
# Hubs met for the first time per day (0 = no limit), counted apart for those the people
# here ask for and those that call.
new_peers_per_day = 50

[watch]
# Thresholds of `shelfgauge hub status` (and so of shelfgauge-hub-watch): a warning
# when the stored bytes reach this share of `limits.max_total_bytes`, in percent.
storage_percent = 80
# A warning when the hub refused this many requests by a limit in the last hour
# (0 = never).
refusals_per_hour = 100
# A warning when a library's mailbox holds this share of `lending.max_mailbox_bytes`,
# in percent (1 to 100).
mailbox_percent = 80
# A file the serving hub rewrites every minute with its warnings, for a watch script
# that may not read the data directory (an absolute path, e.g.
# "/run/shelfgauge-hub/watch.txt"; empty = none).
status_file = ""
"#;

/// The keys a running hub keeps until it is restarted: the listener, the `Host`
/// allowlist and the proxies are set up once, and the blob size is the body limit of
/// its route. `hub reload` logs which of them changed.
pub const RESTART_ONLY: &[&str] = &[
    "server.bind",
    "server.port",
    "server.allowed_hosts",
    "server.base_path",
    "server.trusted_proxies",
    "server.db_readers",
    "limits.max_blob_bytes",
];

/// The most read-only database connections, `[server] db_readers`.
pub const MAX_DB_READERS: u32 = 32;

/// A machine limit (Phase A, decision 9): `"auto"` (the default), derived by the hub
/// from the server it runs on at start and at `hub reload`
/// ([`super::machine`]), or a number, which always wins.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::config::{Auto, HubConfig};
///
/// let config: HubConfig = toml::from_str("[server]\ndb_readers = 8\n").unwrap();
/// assert_eq!(config.server.db_readers, Auto::Value(8));
/// let config: HubConfig = toml::from_str("[server]\ndb_readers = \"auto\"\n").unwrap();
/// assert_eq!(config.server.db_readers, Auto::Auto);
/// assert_eq!(Auto::Value(8).or(4), 8);
/// assert_eq!(Auto::<u32>::Auto.or(4), 4);
/// ```
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Auto<T> {
    /// Derived from the server.
    #[default]
    Auto,
    /// Set by the operator.
    Value(T),
}

impl<T: Copy> Auto<T> {
    /// The value set, else `auto` (the derived one).
    pub fn or(self, auto: T) -> T {
        match self {
            Self::Auto => auto,
            Self::Value(value) => value,
        }
    }
}

impl<T: Serialize> Serialize for Auto<T> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Auto<T> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw<T> {
            Value(T),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Value(value) => Ok(Self::Value(value)),
            Raw::Text(text) if text == "auto" => Ok(Self::Auto),
            Raw::Text(_) => Err(serde::de::Error::custom("expected a number or \"auto\"")),
        }
    }
}

/// The complete configuration of a hub.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HubConfig {
    /// The `[server]` section.
    pub server: HubServerConfig,
    /// The `[libraries]` section.
    pub libraries: LibrariesConfig,
    /// The `[operator]` section.
    pub operator: OperatorConfig,
    /// The `[quotas]` section.
    pub quotas: QuotasConfig,
    /// The `[limits]` section.
    pub limits: LimitsConfig,
    /// The `[passwords]` section.
    pub passwords: PasswordsConfig,
    /// The `[lookup]` section.
    pub lookup: LookupConfig,
    /// The `[lending]` section.
    pub lending: LendingConfig,
    /// The `[mail]` section.
    pub mail: MailConfig,
    /// The `[network]` section.
    pub network: NetworkConfig,
    /// The `[watch]` section.
    pub watch: WatchConfig,
    /// The values of the machine limits set to `"auto"` on the server the hub runs
    /// on ([`HubConfig::resolve`]); `None`: not resolved, today's defaults
    /// ([`super::machine::Resolved::default`]).
    #[serde(skip)]
    pub machine: Option<super::machine::Resolved>,
}

/// With which hubs a hub exchanges: `[network] exchange`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Exchange {
    /// With every hub the operator does not deny.
    #[default]
    Open,
    /// Only with the hubs the operator allows.
    Listed,
    /// With none.
    Off,
}

/// The `[network]` section: exchange with other hubs (V3 Phase 58,
/// [`super::network`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// With which hubs.
    pub exchange: Exchange,
    /// This hub's name; empty: see [`HubConfig::network_name`].
    pub name: String,
    /// Hubs that may have a private address or another port.
    pub private_peers: Vec<String>,
    /// Requests of one hub per day (0 = no limit).
    pub requests_per_peer_per_day: u32,
    /// Requests of one person or library to other hubs per day (0 = no limit).
    pub requests_per_account_per_day: u32,
    /// Hubs met for the first time per day (0 = no limit).
    pub new_peers_per_day: u32,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            exchange: Exchange::default(),
            name: String::new(),
            private_peers: Vec::new(),
            requests_per_peer_per_day: 1000,
            requests_per_account_per_day: 50,
            new_peers_per_day: 50,
        }
    }
}

impl NetworkConfig {
    /// Whether the hub `name` (normalized) is one of `private_peers`.
    pub fn is_private(&self, name: &str) -> bool {
        self.private_peers.iter().any(|p| p == name)
    }
}

/// The `[server]` section: where the hub listens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HubServerConfig {
    /// Address to listen on; any address is allowed (tokens authenticate).
    pub bind: IpAddr,
    /// Fixed port; a busy port is a hard error.
    pub port: u16,
    /// Extra accepted `Host` header values (the hub's name behind a reverse proxy).
    pub allowed_hosts: Vec<String>,
    /// URL prefix for all routes; normalized to `/` or `/a/b` (no trailing slash).
    pub base_path: String,
    /// Addresses or CIDR ranges of reverse proxies whose `X-Forwarded-For` names the
    /// client of a request (for the per-address limits); by default loopback (a proxy
    /// or tunnel agent on the hub's machine).
    pub trusted_proxies: Vec<String>,
    /// Read-only database connections beside the writer (1–32), or `auto`
    /// ([`super::machine::auto_db_readers`]); restart only.
    pub db_readers: Auto<u32>,
}

impl Default for HubServerConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: DEFAULT_HUB_PORT,
            allowed_hosts: Vec::new(),
            base_path: "/".to_owned(),
            trusted_proxies: vec!["127.0.0.1".to_owned(), "::1".to_owned()],
            db_readers: Auto::Auto,
        }
    }
}

impl HubServerConfig {
    /// The same values as a library's [`ServerConfig`], for the shared `Host` allowlist
    /// and the listener.
    pub fn as_server_config(&self) -> ServerConfig {
        ServerConfig {
            bind: self.bind,
            port: self.port,
            allowed_hosts: self.allowed_hosts.clone(),
            base_path: self.base_path.clone(),
            ..ServerConfig::default()
        }
    }
}

/// Who may create a library: `[libraries] registration`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Registration {
    /// Only with a one-time invite code from `shelfgauge hub invite`.
    #[default]
    Invite,
    /// Anyone who reaches the hub.
    Open,
    /// Nobody, not even with an invite code.
    Closed,
}

impl Registration {
    /// The value as written in `hub.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invite => "invite",
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

/// The default [`LibrariesConfig::registration_pow`]: about 3 s on a weak computer.
pub const DEFAULT_REGISTRATION_POW: u8 = 18;

/// The largest [`LibrariesConfig::registration_pow`]: with the two bits added under
/// load, a minute or more on a fast computer.
pub const MAX_REGISTRATION_POW: u8 = 24;

/// The smallest `[libraries] max_vault_bytes`: a library with its most members and
/// keys fits in it.
pub const MIN_VAULT_BYTES: u64 = 64 * 1024;

/// The `[libraries]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibrariesConfig {
    /// Who may create a library.
    pub registration: Registration,
    /// The most libraries the hub keeps; 0 = no limit.
    pub max_libraries: u64,
    /// How long a hub invite code is valid, in days (at least 1).
    pub invite_days: u32,
    /// With open registration: libraries created per client address and day; 0 = no
    /// limit.
    pub new_libraries_per_address_per_day: u32,
    /// With open registration: the bits of each puzzle of the proof of work of a new
    /// library on a quiet hub; 0 = none (at most [`MAX_REGISTRATION_POW`]).
    pub registration_pow: u8,
    /// With open registration: new libraries per hour on the whole hub; 0 = no limit.
    pub new_libraries_per_hour: u32,
    /// Days of a new library's probation; 0 = none.
    pub probation_days: u32,
    /// The most bytes a library in probation stores (below its quota); 0 = its quota
    /// only.
    pub probation_max_bytes: u64,
    /// The most accounts of a library in probation (1 to [`MAX_LIBRARY_ACCOUNTS`];
    /// never above `max_members`).
    pub probation_max_members: u64,
    /// New member invites per UTC day of a library in probation; 0 = no limit.
    pub probation_invites_per_day: u32,
    /// New member invites per UTC day of a library after probation; 0 = no limit.
    pub invites_per_day: u32,
    /// Days after which a library nobody used is deleted; 0 = never.
    pub unused_library_days: u32,
    /// The days online a used library needs after probation to be established.
    pub established_active_days: u32,
    /// Days before the handle of a deleted established library may be taken again; 0 =
    /// never.
    pub handle_reuse_days: u32,
    /// Days before the name of a deleted account, or the handle of a deleted library
    /// that was used but not established, may be taken again; 0 = never.
    pub name_reuse_days: u32,
    /// Days without a request after which a member account (by its own devices) or a
    /// library (by its token or any device of its accounts) is deleted; 0 = never.
    pub expiry_days: u32,
    /// How many days ahead the library's admin is shown a member's expiry date.
    pub expiry_warning_days: u32,
    /// Days a member account the admin deleted stays, read only, before it goes (0 = at
    /// once).
    pub deletion_delay_days: u32,
    /// The longest a member invite is valid, in days (at least 1).
    pub member_invite_max_days: u32,
    /// The most accounts of a library, the owner's included, with the pending invites
    /// of new people (1 to [`MAX_LIBRARY_ACCOUNTS`]).
    pub max_members: u64,
    /// Hours between the start of a library's recovery with its code and the vault
    /// and new token being handed out (V3 Phase 48.1, S36); 0 = at once.
    pub recovery_delay_hours: u32,
    /// The largest sealed vault of a library, in bytes (V3 Phase 48.1).
    pub max_vault_bytes: u64,
}

impl Default for LibrariesConfig {
    fn default() -> Self {
        Self {
            registration: Registration::Invite,
            max_libraries: 0,
            invite_days: 7,
            new_libraries_per_address_per_day: 3,
            registration_pow: DEFAULT_REGISTRATION_POW,
            new_libraries_per_hour: 30,
            probation_days: 14,
            probation_max_bytes: 256 * 1024 * 1024,
            probation_max_members: 6,
            probation_invites_per_day: 3,
            invites_per_day: 10,
            unused_library_days: 7,
            established_active_days: 30,
            handle_reuse_days: 0,
            name_reuse_days: 180,
            expiry_days: 0,
            expiry_warning_days: 30,
            deletion_delay_days: 14,
            member_invite_max_days: 7,
            max_members: 16,
            recovery_delay_hours: 72,
            max_vault_bytes: 4 * 1024 * 1024,
        }
    }
}

/// The `[operator]` section: who runs the hub, on what terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OperatorConfig {
    /// Who runs the hub; empty = not said.
    pub name: String,
    /// An e-mail address or an `https://` URL for abuse reports; empty = none.
    pub contact: String,
    /// The terms of use: a plain text file in the data directory; empty = none.
    pub terms_file: String,
    /// The version of the terms; empty = none. A reader asks again when it changes.
    pub terms_version: String,
}

impl Default for OperatorConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            contact: String::new(),
            terms_file: "terms.txt".to_owned(),
            terms_version: String::new(),
        }
    }
}

/// The longest `[operator] name` and `contact`, in characters.
const MAX_OPERATOR_TEXT: usize = 200;

/// The longest `[operator] terms_version`, in characters.
const MAX_TERMS_VERSION: usize = 64;

/// The `[quotas]` section, 0 = no limit: bytes and publications per library, devices
/// per account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotasConfig {
    /// Stored bytes of a library: its publication blobs and its accounts' records.
    pub max_bytes: u64,
    /// Publications of a library.
    pub max_publications: u64,
    /// Devices of an account (the library's token is not one).
    pub max_devices: u64,
}

/// The default [`QuotasConfig::max_devices`].
pub const DEFAULT_MAX_DEVICES: u64 = 5;

impl Default for QuotasConfig {
    fn default() -> Self {
        Self {
            max_bytes: 0,
            max_publications: 0,
            max_devices: DEFAULT_MAX_DEVICES,
        }
    }
}

/// The smallest Argon2id memory cost of a hub password, in KiB (OWASP's minimum; the
/// reader app refuses weaker parameters).
pub const MIN_PASSWORD_MEMORY_KIB: u32 = shelfgauge_core::password::MIN_MEMORY_KIB;

/// The smallest Argon2id iteration count of a hub password.
pub const MIN_PASSWORD_ITERATIONS: u32 = shelfgauge_core::password::MIN_ITERATIONS;

/// The `[passwords]` section: the Argon2id parameters given out for new and changed
/// hub passwords (the lanes are always 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PasswordsConfig {
    /// Memory in KiB (at least [`MIN_PASSWORD_MEMORY_KIB`]).
    pub memory_kib: u32,
    /// Iterations (at least [`MIN_PASSWORD_ITERATIONS`]).
    pub iterations: u32,
}

impl Default for PasswordsConfig {
    fn default() -> Self {
        Self {
            memory_kib: MIN_PASSWORD_MEMORY_KIB,
            iterations: MIN_PASSWORD_ITERATIONS,
        }
    }
}

/// The `[limits]` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    /// The largest blob in bytes (at least 1024).
    pub max_blob_bytes: u64,
    /// The most bytes stored for all libraries together; 0 = no limit; `auto`:
    /// 70 % of the data directory's disk ([`super::machine::Machine::resolve`]).
    /// Read it through [`HubConfig::max_total_bytes`].
    pub max_total_bytes: Auto<u64>,
    /// Days without opens after which a publication is deleted; 0 = never.
    pub publication_expiry_days: u32,
    /// API requests per minute and device token (at least 1).
    pub requests_per_minute: u32,
    /// Requests per hour to the routes without a token, per client address (at least 1).
    pub public_requests_per_hour: u32,
    /// Calls held open at once on the hub (0 = none is held); `auto`: what the open
    /// files, the memory and the CPUs carry. Read it through
    /// [`HubConfig::max_held_calls`].
    pub max_held_calls: Auto<u32>,
    /// Calls held open at once per token (at most `max_held_calls`).
    pub max_held_calls_per_token: u32,
    /// Load shedding: the smoothed wait for the database, in milliseconds, over which
    /// the reads that may be shed get `503 busy` ([`super::shed`]); 0 = never.
    pub shed_wait_ms: u32,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            max_total_bytes: Auto::Auto,
            publication_expiry_days: 0,
            requests_per_minute: 600,
            public_requests_per_hour: 60,
            max_held_calls: Auto::Auto,
            max_held_calls_per_token: super::held::MAX_HELD_PER_TOKEN as u32,
            shed_wait_ms: 500,
        }
    }
}

/// The `[lookup]` section: looking libraries up by address (V3 Phase 48, S34).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LookupConfig {
    /// Lookups per hour and account; 0 = no limit.
    pub per_hour: u32,
    /// Answers "no such address" per day and account; 0 = no limit.
    pub unknown_per_day: u32,
    /// The largest signed card in bytes ([`MIN_CARD_BYTES`] to [`MAX_CARD_BYTES`]).
    pub max_card_bytes: u32,
    /// Key changes a library keeps; 0 = no limit.
    pub max_key_changes: u32,
}

/// The smallest `lookup.max_card_bytes`.
pub const MIN_CARD_BYTES: u32 = 256;

/// The largest `lookup.max_card_bytes` (what a reader reads of a document).
pub const MAX_CARD_BYTES: u32 = shelfgauge_core::card::MAX_DOCUMENT_BYTES as u32;

impl Default for LookupConfig {
    fn default() -> Self {
        Self {
            per_hour: 60,
            unknown_per_day: 20,
            max_card_bytes: 2048,
            max_key_changes: 100,
        }
    }
}

/// The `[lending]` section: libraries' mailboxes and the tokens between a person and
/// another library (V3 Phase 49, decision 2, S26, S27).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LendingConfig {
    /// Days an access request waits for its answer ([`MIN_REQUEST_DAYS`] to
    /// [`MAX_REQUEST_DAYS`]).
    pub access_request_days: u32,
    /// The largest mailbox or reply record in bytes ([`MIN_RECORD_BYTES`] to
    /// [`MAX_RECORD_BYTES`]).
    pub max_record_bytes: u32,
    /// The most bytes of one library's mailbox (at least `max_record_bytes`).
    pub max_mailbox_bytes: u64,
    /// New access requests per day and sender account; 0 = no limit.
    pub access_requests_per_day: u32,
    /// Writes per day and reply token; 0 = no limit.
    pub reply_writes_per_day: u32,
    /// Records kept at once per reply token; 0 = no limit.
    pub reply_records: u32,
    /// Read tokens per library; 0 = no limit.
    pub max_grants: u32,
    /// Blocked accounts per library; 0 = no limit.
    pub max_blocks: u32,
    /// Days a granted reply token lives after the lending library last kept it
    /// ([`MIN_GRANT_REPLY_DAYS`] to [`MAX_GRANT_REPLY_DAYS`]): a library gone longer
    /// loses its writing rights (V3 Phase 50).
    pub grant_reply_days: u32,
    /// Reads of an audience catalog per read token and minute; 0 = no limit (V3
    /// Phase 51).
    pub reads_per_minute: u32,
    /// Whether libraries may share books with the people of other libraries they
    /// granted access (V3 Phase 52); off by default.
    pub outsiders: bool,
    /// Books one person may ask one library for per day ([`MIN_BOOK_REQUESTS`] to
    /// [`MAX_BOOK_REQUESTS`]).
    pub book_requests_per_day: u32,
    /// Days an unanswered book request waits ([`MIN_BOOK_REQUEST_DAYS`] to
    /// [`MAX_BOOK_REQUEST_DAYS`]).
    pub book_request_days: u32,
    /// The most days a shared copy stays on the hub from its upload
    /// ([`MIN_LENT_COPY_DAYS`] to [`MAX_LENT_COPY_DAYS`]).
    pub max_lent_copy_days: u32,
    /// Reads of shared copies per read token and minute; 0 = no limit.
    pub book_reads_per_minute: u32,
}

/// The fewest `lending.book_requests_per_day`.
pub const MIN_BOOK_REQUESTS: u32 = 1;

/// The most `lending.book_requests_per_day`.
pub const MAX_BOOK_REQUESTS: u32 = 100;

/// The shortest `lending.book_request_days`.
pub const MIN_BOOK_REQUEST_DAYS: u32 = 1;

/// The longest `lending.book_request_days`.
pub const MAX_BOOK_REQUEST_DAYS: u32 = 30;

/// The shortest `lending.max_lent_copy_days`.
pub const MIN_LENT_COPY_DAYS: u32 = 1;

/// The longest `lending.max_lent_copy_days`.
pub const MAX_LENT_COPY_DAYS: u32 = 30;

/// The shortest `lending.grant_reply_days` (more than the library's renewal margin).
pub const MIN_GRANT_REPLY_DAYS: u32 = 60;

/// The longest `lending.grant_reply_days`.
pub const MAX_GRANT_REPLY_DAYS: u32 = 3650;

/// The shortest `lending.access_request_days`.
pub const MIN_REQUEST_DAYS: u32 = 1;

/// The longest `lending.access_request_days`.
pub const MAX_REQUEST_DAYS: u32 = 365;

/// The smallest `lending.max_record_bytes`: the largest request, answer or message
/// between a library and a person of another one
/// ([`shelfgauge_core::access::MAX_RECORD_LEN`]).
pub const MIN_RECORD_BYTES: u32 = shelfgauge_core::access::MAX_RECORD_LEN as u32;

/// The largest `lending.max_record_bytes`.
pub const MAX_RECORD_BYTES: u32 = 65_536;

impl Default for LendingConfig {
    fn default() -> Self {
        Self {
            access_request_days: 30,
            max_record_bytes: 4096,
            max_mailbox_bytes: 1_048_576,
            access_requests_per_day: 10,
            reply_writes_per_day: 50,
            reply_records: 20,
            max_grants: 500,
            max_blocks: 1000,
            grant_reply_days: 365,
            reads_per_minute: 120,
            outsiders: false,
            book_requests_per_day: 3,
            book_request_days: 7,
            max_lent_copy_days: 3,
            book_reads_per_minute: 600,
        }
    }
}

/// The `[mail]` section: letters between people of the hub (V3 Phase 53, S25, S27).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailConfig {
    /// The largest letter as sealed, in bytes ([`MIN_LETTER_BYTES`] to
    /// [`MAX_LETTER_BYTES`]).
    pub max_letter_bytes: u32,
    /// Letters per day and sender account; 0 = no limit.
    pub letters_per_day: u32,
    /// New correspondents (outside the sender's library, never written to) per day and
    /// account; 0 = no limit.
    pub new_correspondents_per_day: u32,
    /// Letters per day of all accounts of one library and its replies; 0 = no limit.
    pub library_letters_per_day: u32,
    /// The share of the recipient's library quota, in percent (1 to 100), above which
    /// letters are refused (books before mail).
    pub quota_percent: u8,
    /// Days a library may reply to a letter in its mailbox ([`MIN_LIBRARY_REPLY_DAYS`]
    /// to [`MAX_LIBRARY_REPLY_DAYS`]).
    pub library_reply_days: u32,
    /// Accounts a person allows letters from; 0 = no limit.
    pub max_allowed: u32,
    /// Accounts a person blocks; 0 = no limit.
    pub max_blocks: u32,
    /// The most members of a group conversation, the starter included
    /// ([`MIN_GROUP_MEMBERS`] to [`MAX_GROUP_MEMBERS`], V3 Phase 53.1): a request
    /// carries at most one copy fewer.
    pub group_members: u32,
    /// The groups one account joins (its passes); 0 = no limit.
    pub groups_per_account: u32,
}

/// The smallest `mail.group_members`.
pub const MIN_GROUP_MEMBERS: u32 = 2;

/// The largest `mail.group_members` (the format's bound,
/// [`shelfgauge_core::group::MAX_MEMBERS`]).
pub const MAX_GROUP_MEMBERS: u32 = shelfgauge_core::group::MAX_MEMBERS as u32;

/// The smallest `mail.max_letter_bytes`.
pub const MIN_LETTER_BYTES: u32 = 1024;

/// The largest `mail.max_letter_bytes`.
pub const MAX_LETTER_BYTES: u32 = 65_536;

/// The shortest `mail.library_reply_days`.
pub const MIN_LIBRARY_REPLY_DAYS: u32 = 1;

/// The longest `mail.library_reply_days`.
pub const MAX_LIBRARY_REPLY_DAYS: u32 = 365;

impl Default for MailConfig {
    fn default() -> Self {
        Self {
            max_letter_bytes: 16_384,
            letters_per_day: 50,
            new_correspondents_per_day: 20,
            library_letters_per_day: 500,
            quota_percent: 90,
            library_reply_days: 30,
            max_allowed: 500,
            max_blocks: 200,
            group_members: 20,
            groups_per_account: 50,
        }
    }
}

/// The `[watch]` section: when `shelfgauge hub status` warns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    /// The share of `limits.max_total_bytes` stored that is warned about, in percent
    /// (1 to 100).
    pub storage_percent: u8,
    /// Requests refused by a limit in the last hour that are warned about; 0 = never.
    pub refusals_per_hour: u32,
    /// The share of `lending.max_mailbox_bytes` held in one library's mailbox that is
    /// warned about, in percent (1 to 100; V3 Phase 56).
    pub mailbox_percent: u8,
    /// The file the serving hub rewrites every minute with its warnings (an absolute
    /// path; empty = none).
    pub status_file: String,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            storage_percent: 80,
            refusals_per_hour: 100,
            mailbox_percent: 80,
            status_file: String::new(),
        }
    }
}

impl HubConfig {
    /// Writes [`DEFAULT_HUB_TOML`] to `path` unless the file exists; returns whether it
    /// was created.
    pub fn create_default(path: &Path) -> Result<bool> {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                file.write_all(DEFAULT_HUB_TOML.as_bytes())
                    .map_err(|e| Error::io(path, e))?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// Loads and validates the config file at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        Self::from_toml(&text, path)
    }

    /// Parses and validates config file content; `path` is only used in error messages.
    /// An unknown key is an error ([`Error::ConfigSyntax`] naming every one).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::Path;
    /// use shelfgauge::hub::config::{HubConfig, Registration};
    ///
    /// let text = "[libraries]\nregistration = \"open\"\n";
    /// let config = HubConfig::from_toml(text, Path::new("hub.toml")).unwrap();
    /// assert_eq!(config.libraries.registration, Registration::Open);
    /// assert!(HubConfig::from_toml("[server]\nprot = 1\n", Path::new("hub.toml")).is_err());
    /// ```
    pub fn from_toml(text: &str, path: &Path) -> Result<Self> {
        let syntax_error = |e: toml::de::Error| Error::ConfigSyntax {
            path: path.to_owned(),
            message: e.to_string().trim_end().to_owned(),
        };
        let deserializer = toml::de::Deserializer::parse(text).map_err(syntax_error)?;
        let mut unknown_keys = Vec::new();
        let mut config: Self = serde_ignored::deserialize(deserializer, |key| {
            unknown_keys.push(key.to_string());
        })
        .map_err(syntax_error)?;
        if !unknown_keys.is_empty() {
            unknown_keys.sort();
            return Err(Error::ConfigSyntax {
                path: path.to_owned(),
                message: format!(
                    "unknown key{} {} (a typo, or a key of another version of shelfgauge; \
                     the hub.toml a new hub creates lists every key)",
                    if unknown_keys.len() == 1 { "" } else { "s" },
                    unknown_keys
                        .iter()
                        .map(|k| format!("`{k}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        config.validate().map_err(|error| Error::InvalidConfig {
            path: path.to_owned(),
            error,
        })?;
        Ok(config)
    }

    /// Checks all values and normalizes `server.base_path` in place.
    pub fn validate(&mut self) -> Result<(), ConfigError> {
        if self.server.port == 0 {
            return Err(ConfigError::new(
                "server.port",
                "must be between 1 and 65535",
            ));
        }
        for host in &self.server.allowed_hosts {
            if host.is_empty() || host.contains(['/', '@', ' ', '#', '?']) {
                return Err(ConfigError::new(
                    "server.allowed_hosts",
                    format!("{host:?} is not a host name (`name` or `name:port`)"),
                ));
            }
        }
        for proxy in &self.server.trusted_proxies {
            if super::limits::IpRange::parse(proxy).is_none() {
                return Err(ConfigError::new(
                    "server.trusted_proxies",
                    format!("{proxy:?} is not an address or a CIDR range (`10.0.0.0/8`)"),
                ));
            }
        }
        self.server.base_path = normalize_base_path(&self.server.base_path)
            .map_err(|message| ConfigError::new("server.base_path", message))?;
        if let Auto::Value(n) = self.server.db_readers
            && !(1..=MAX_DB_READERS).contains(&n)
        {
            return Err(ConfigError::new(
                "server.db_readers",
                format!("must be between 1 and {MAX_DB_READERS}, or \"auto\""),
            ));
        }
        for (key, text) in [
            ("operator.name", &self.operator.name),
            ("operator.contact", &self.operator.contact),
        ] {
            if text.chars().count() > MAX_OPERATOR_TEXT || text.chars().any(char::is_control) {
                return Err(ConfigError::new(
                    key,
                    format!("must be one line of at most {MAX_OPERATOR_TEXT} characters"),
                ));
            }
        }
        let terms = &self.operator.terms_file;
        if terms.contains(['/', '\\']) || terms == "." || terms == ".." {
            return Err(ConfigError::new(
                "operator.terms_file",
                "must be a file name in the data directory",
            ));
        }
        if self.libraries.invite_days == 0 {
            return Err(ConfigError::new(
                "libraries.invite_days",
                "must be at least 1",
            ));
        }
        if self.libraries.member_invite_max_days == 0 {
            return Err(ConfigError::new(
                "libraries.member_invite_max_days",
                "must be at least 1",
            ));
        }
        if self.passwords.memory_kib < MIN_PASSWORD_MEMORY_KIB {
            return Err(ConfigError::new(
                "passwords.memory_kib",
                format!("must be at least {MIN_PASSWORD_MEMORY_KIB}"),
            ));
        }
        if self.passwords.iterations < MIN_PASSWORD_ITERATIONS {
            return Err(ConfigError::new(
                "passwords.iterations",
                format!("must be at least {MIN_PASSWORD_ITERATIONS}"),
            ));
        }
        if self.limits.max_blob_bytes < 1024 {
            return Err(ConfigError::new(
                "limits.max_blob_bytes",
                "must be at least 1024",
            ));
        }
        if self.limits.requests_per_minute == 0 {
            return Err(ConfigError::new(
                "limits.requests_per_minute",
                "must be at least 1",
            ));
        }
        if self.limits.public_requests_per_hour == 0 {
            return Err(ConfigError::new(
                "limits.public_requests_per_hour",
                "must be at least 1",
            ));
        }
        if !(MIN_CARD_BYTES..=MAX_CARD_BYTES).contains(&self.lookup.max_card_bytes) {
            return Err(ConfigError::new(
                "lookup.max_card_bytes",
                format!("must be between {MIN_CARD_BYTES} and {MAX_CARD_BYTES}"),
            ));
        }
        let lending = &self.lending;
        if !(MIN_REQUEST_DAYS..=MAX_REQUEST_DAYS).contains(&lending.access_request_days) {
            return Err(ConfigError::new(
                "lending.access_request_days",
                format!("must be between {MIN_REQUEST_DAYS} and {MAX_REQUEST_DAYS}"),
            ));
        }
        if !(MIN_RECORD_BYTES..=MAX_RECORD_BYTES).contains(&lending.max_record_bytes) {
            return Err(ConfigError::new(
                "lending.max_record_bytes",
                format!("must be between {MIN_RECORD_BYTES} and {MAX_RECORD_BYTES}"),
            ));
        }
        if !(MIN_GRANT_REPLY_DAYS..=MAX_GRANT_REPLY_DAYS).contains(&lending.grant_reply_days) {
            return Err(ConfigError::new(
                "lending.grant_reply_days",
                format!("must be between {MIN_GRANT_REPLY_DAYS} and {MAX_GRANT_REPLY_DAYS}"),
            ));
        }
        let ranges = [
            (
                "lending.book_requests_per_day",
                lending.book_requests_per_day,
                MIN_BOOK_REQUESTS,
                MAX_BOOK_REQUESTS,
            ),
            (
                "lending.book_request_days",
                lending.book_request_days,
                MIN_BOOK_REQUEST_DAYS,
                MAX_BOOK_REQUEST_DAYS,
            ),
            (
                "lending.max_lent_copy_days",
                lending.max_lent_copy_days,
                MIN_LENT_COPY_DAYS,
                MAX_LENT_COPY_DAYS,
            ),
        ];
        for (key, value, min, max) in ranges {
            if !(min..=max).contains(&value) {
                return Err(ConfigError::new(
                    key,
                    format!("must be between {min} and {max}"),
                ));
            }
        }
        let mail = &self.mail;
        if !(MIN_LETTER_BYTES..=MAX_LETTER_BYTES).contains(&mail.max_letter_bytes) {
            return Err(ConfigError::new(
                "mail.max_letter_bytes",
                format!("must be between {MIN_LETTER_BYTES} and {MAX_LETTER_BYTES}"),
            ));
        }
        if !(1..=100).contains(&mail.quota_percent) {
            return Err(ConfigError::new(
                "mail.quota_percent",
                "must be between 1 and 100",
            ));
        }
        if !(MIN_LIBRARY_REPLY_DAYS..=MAX_LIBRARY_REPLY_DAYS).contains(&mail.library_reply_days) {
            return Err(ConfigError::new(
                "mail.library_reply_days",
                format!("must be between {MIN_LIBRARY_REPLY_DAYS} and {MAX_LIBRARY_REPLY_DAYS}"),
            ));
        }
        if !(MIN_GROUP_MEMBERS..=MAX_GROUP_MEMBERS).contains(&mail.group_members) {
            return Err(ConfigError::new(
                "mail.group_members",
                format!("must be between {MIN_GROUP_MEMBERS} and {MAX_GROUP_MEMBERS}"),
            ));
        }
        // Up to the default of 20 a smaller letter size only shortens the invites (the
        // reader measures them); above it the longest one must fit.
        let invite = shelfgauge_core::mail::largest_invite_len(mail.group_members as usize);
        if mail.group_members > MailConfig::default().group_members
            && invite > mail.max_letter_bytes as usize
        {
            return Err(ConfigError::new(
                "mail.group_members",
                format!(
                    "an invite to a group of {} takes up to {invite} bytes: set \
                     `mail.max_letter_bytes` ({}) to at least that",
                    mail.group_members, mail.max_letter_bytes
                ),
            ));
        }
        if lending.max_mailbox_bytes < u64::from(lending.max_record_bytes) {
            return Err(ConfigError::new(
                "lending.max_mailbox_bytes",
                format!(
                    "is less than `lending.max_record_bytes` ({})",
                    lending.max_record_bytes
                ),
            ));
        }
        if !(1..=MAX_LIBRARY_ACCOUNTS).contains(&self.libraries.max_members) {
            return Err(ConfigError::new(
                "libraries.max_members",
                format!(
                    "must be between 1 and {MAX_LIBRARY_ACCOUNTS} (the profile limit of a library)"
                ),
            ));
        }
        if self.libraries.registration_pow > MAX_REGISTRATION_POW {
            return Err(ConfigError::new(
                "libraries.registration_pow",
                format!("must be at most {MAX_REGISTRATION_POW}"),
            ));
        }
        if !(1..=MAX_LIBRARY_ACCOUNTS).contains(&self.libraries.probation_max_members) {
            return Err(ConfigError::new(
                "libraries.probation_max_members",
                format!("must be between 1 and {MAX_LIBRARY_ACCOUNTS}"),
            ));
        }
        if self.libraries.max_vault_bytes < MIN_VAULT_BYTES {
            return Err(ConfigError::new(
                "libraries.max_vault_bytes",
                format!("must be at least {MIN_VAULT_BYTES}"),
            ));
        }
        let version = &self.operator.terms_version;
        if version.chars().count() > MAX_TERMS_VERSION || version.chars().any(char::is_control) {
            return Err(ConfigError::new(
                "operator.terms_version",
                format!("must be one line of at most {MAX_TERMS_VERSION} characters"),
            ));
        }
        let network = &mut self.network;
        let names = std::iter::once(("network.name", &mut network.name))
            .filter(|(_, name)| !name.is_empty())
            .chain((network.private_peers.iter_mut()).map(|p| ("network.private_peers", p)));
        for (key, name) in names {
            *name = hub_name(name).ok_or_else(|| {
                ConfigError::new(
                    key,
                    format!(
                        "{name:?} is not a hub's name (`name` or `name:port`; the port 443 is \
                         left out)"
                    ),
                )
            })?;
        }
        if !(1..=100).contains(&self.watch.storage_percent) {
            return Err(ConfigError::new(
                "watch.storage_percent",
                "must be between 1 and 100",
            ));
        }
        if !(1..=100).contains(&self.watch.mailbox_percent) {
            return Err(ConfigError::new(
                "watch.mailbox_percent",
                "must be between 1 and 100",
            ));
        }
        let status_file = &self.watch.status_file;
        if !status_file.is_empty()
            && (!Path::new(status_file).has_root() || status_file.chars().any(char::is_control))
        {
            return Err(ConfigError::new(
                "watch.status_file",
                "must be an absolute path, or empty",
            ));
        }
        self.check_contradictions()
    }

    /// Refuses caps that contradict each other: one that can never be reached because
    /// another, smaller one stops everything before it.
    fn check_contradictions(&self) -> Result<(), ConfigError> {
        // Only between numbers set in the file: an `auto` value depends on the
        // machine, and its contradictions are warnings ([`Self::warnings`]).
        let limits = &self.limits;
        let quotas = &self.quotas;
        if let Auto::Value(held) = limits.max_held_calls
            && limits.max_held_calls_per_token > held
        {
            return Err(ConfigError::new(
                "limits.max_held_calls_per_token",
                format!("is more than `limits.max_held_calls` ({held})"),
            ));
        }
        if let Auto::Value(total) = limits.max_total_bytes
            && total > 0
        {
            if quotas.max_bytes > total {
                return Err(ConfigError::new(
                    "quotas.max_bytes",
                    format!(
                        "is more than the whole hub stores (`limits.max_total_bytes` = {total})"
                    ),
                ));
            }
            if limits.max_blob_bytes > total {
                return Err(ConfigError::new(
                    "limits.max_blob_bytes",
                    format!(
                        "is more than the whole hub stores (`limits.max_total_bytes` = {total})"
                    ),
                ));
            }
        }
        let probation = self.libraries.probation_max_bytes;
        if self.libraries.probation_days > 0 && probation > 0 && limits.max_blob_bytes > probation {
            return Err(ConfigError::new(
                "limits.max_blob_bytes",
                format!(
                    "is more than a library in probation may store \
                     (`libraries.probation_max_bytes` = {probation})"
                ),
            ));
        }
        if quotas.max_bytes > 0 && limits.max_blob_bytes > quotas.max_bytes {
            return Err(ConfigError::new(
                "limits.max_blob_bytes",
                format!(
                    "is more than a library may store (`quotas.max_bytes` = {})",
                    quotas.max_bytes
                ),
            ));
        }
        Ok(())
    }

    /// Valid but risky values, one sentence each: logged at the start and by
    /// `hub reload`, printed by `hub check`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub::config::{HubConfig, Registration};
    ///
    /// let mut config = HubConfig::default();
    /// assert!(config.warnings().is_empty());
    /// config.libraries.registration = Registration::Open;
    /// assert_eq!(config.warnings().len(), 2);
    /// ```
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.libraries.registration == Registration::Open {
            if self.libraries.max_libraries == 0 {
                warnings.push(
                    "registration is open and `libraries.max_libraries` is 0: anyone can \
                     create any number of libraries (V3 concept 3.6)"
                        .to_owned(),
                );
            }
            if self.libraries.registration_pow == 0 {
                warnings.push(
                    "registration is open and `libraries.registration_pow` is 0: a script \
                     creates libraries for free"
                        .to_owned(),
                );
            }
            if self.libraries.new_libraries_per_hour == 0 {
                warnings.push(
                    "registration is open and `libraries.new_libraries_per_hour` is 0: a \
                     flood of new libraries never pauses"
                        .to_owned(),
                );
            }
            if self.max_total_bytes() == 0 {
                warnings.push(
                    "registration is open and `limits.max_total_bytes` is 0: the hub \
                     stores until the disk is full"
                        .to_owned(),
                );
            }
        }
        // A hub nobody reaches by a name (no `allowed_hosts`) has nothing to exchange.
        let named = !self.network.name.is_empty() || !self.server.allowed_hosts.is_empty();
        if self.network.exchange != Exchange::Off && named && self.network_name().is_none() {
            warnings.push(if self.server.base_path == "/" {
                "nothing is exchanged with other hubs: `server.allowed_hosts` does not give \
                 one clear name, set this hub's in `network.name` (or \
                 `network.exchange = \"off\"`)"
                    .to_owned()
            } else {
                "nothing is exchanged with other hubs: they reach a hub only at \
                 `server.base_path = \"/\"` (or set `network.exchange = \"off\"`)"
                    .to_owned()
            });
        }
        let hosts = crate::web::HostAllowlist::new(&self.server.as_server_config());
        if let Some(name) = self.network_name().filter(|name| !hosts.allows(name)) {
            warnings.push(format!(
                "other hubs cannot reach this one: `network.name` {name} is not in \
                 `server.allowed_hosts`"
            ));
        }
        let auto = self.auto();
        if self.limits.max_held_calls == Auto::Auto
            && self.limits.max_held_calls_per_token > auto.max_held_calls
        {
            warnings.push(format!(
                "`limits.max_held_calls_per_token` ({}) is more than `limits.max_held_calls` \
                 (auto: {}) on this machine",
                self.limits.max_held_calls_per_token, auto.max_held_calls
            ));
        }
        if self.limits.max_total_bytes == Auto::Auto
            && auto.max_total_bytes > 0
            && self.quotas.max_bytes > auto.max_total_bytes
        {
            warnings.push(format!(
                "`quotas.max_bytes` ({}) is more than `limits.max_total_bytes` (auto: {}): \
                 the disk holds less than one library's quota",
                self.quotas.max_bytes, auto.max_total_bytes
            ));
        }
        warnings
    }

    /// This hub's name in addresses and for other hubs: `network.name`, else the only
    /// entry of `server.allowed_hosts`; `None` when the hub exchanges nothing (switched
    /// off, below a path, or without one clear name).
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub::config::HubConfig;
    ///
    /// let mut config = HubConfig::default();
    /// assert_eq!(config.network_name(), None);
    /// config.server.allowed_hosts = vec!["Hub.Example.org".into()];
    /// assert_eq!(config.network_name().as_deref(), Some("hub.example.org"));
    /// config.server.allowed_hosts.push("other.example.org".into());
    /// assert_eq!(config.network_name(), None);
    /// ```
    pub fn network_name(&self) -> Option<String> {
        if self.network.exchange == Exchange::Off || self.server.base_path != "/" {
            return None;
        }
        match (self.network.name.as_str(), &self.server.allowed_hosts[..]) {
            ("", [only]) => hub_name(only),
            ("", _) => None,
            (name, _) => hub_name(name),
        }
    }

    /// The values of the machine limits on this machine (`auto`), or today's defaults
    /// before [`resolve`](Self::resolve).
    pub fn auto(&self) -> super::machine::Resolved {
        self.machine.clone().unwrap_or_default()
    }

    /// Puts in the values of the machine limits set to `"auto"` for `machine` and a
    /// hub that stores `stored` bytes; numbers set in the file stay as they are.
    pub fn resolve(&mut self, machine: &super::machine::Machine, stored: u64) {
        self.machine = Some(machine.resolve(stored));
    }

    /// `[limits] max_held_calls` in force: the number set, or the `auto` value.
    pub fn max_held_calls(&self) -> u32 {
        self.limits.max_held_calls.or(self.auto().max_held_calls)
    }

    /// `[limits] max_total_bytes` in force (0: no limit): the number set, or the
    /// `auto` value.
    pub fn max_total_bytes(&self) -> u64 {
        self.limits.max_total_bytes.or(self.auto().max_total_bytes)
    }

    /// `[server] db_readers` in force: the number set, or the `auto` value.
    pub fn db_readers(&self) -> u32 {
        self.server.db_readers.or(self.auto().db_readers)
    }

    /// The machine limits as `(dotted key, value in force, source)`: `hub.toml` for a
    /// number set, else `auto: 2 CPUs, 3.8 GiB, ...`.
    pub fn machine_limits(&self) -> Vec<(&'static str, u64, String)> {
        let auto = self.auto();
        let source = |set: bool| match set {
            true => "set".to_owned(),
            false => format!("auto: {}", auto.source),
        };
        vec![
            (
                "limits.max_held_calls",
                u64::from(self.max_held_calls()),
                source(self.limits.max_held_calls != Auto::Auto),
            ),
            (
                "limits.max_total_bytes",
                self.max_total_bytes(),
                source(self.limits.max_total_bytes != Auto::Auto),
            ),
            (
                "server.db_readers",
                u64::from(self.db_readers()),
                source(self.server.db_readers != Auto::Auto),
            ),
        ]
    }

    /// What the machine suggests for the policy limits, which are never derived
    /// (decision 9): how many libraries the storage holds at the full quota against
    /// `libraries.max_libraries`. For `hub check`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge::hub::config::{Auto, HubConfig};
    ///
    /// let mut config = HubConfig::default();
    /// config.limits.max_total_bytes = Auto::Value(1000);
    /// config.quotas.max_bytes = 100;
    /// config.libraries.max_libraries = 30;
    /// let notes = config.suggestions();
    /// assert!(notes[0].contains("about 10 libraries"), "{notes:?}");
    /// ```
    pub fn suggestions(&self) -> Vec<String> {
        let (total, quota) = (self.max_total_bytes(), self.quotas.max_bytes);
        if total == 0 || quota == 0 {
            return Vec::new();
        }
        let fit = total / quota;
        let max = match self.libraries.max_libraries {
            0 => "no limit".to_owned(),
            n => n.to_string(),
        };
        vec![format!(
            "the storage (`limits.max_total_bytes` = {total}) holds about {fit} libraries at \
             the full quota (`quotas.max_bytes` = {quota}); `libraries.max_libraries` is {max}"
        )]
    }

    /// The machine limits for the log and `hub limits`:
    /// `limits.max_held_calls=10000 (auto: 2 CPUs, 3.8 GiB, 65536 files, ...) ...`.
    pub fn machine_line(&self) -> String {
        (self.machine_limits().iter())
            .map(|(key, value, source)| format!("{key}={value} ({source})"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The keys of [`RESTART_ONLY`] whose values differ between `self` (the running
    /// hub's) and `new`.
    pub fn restart_only_changes(&self, new: &Self) -> Vec<&'static str> {
        let (a, b) = (&self.server, &new.server);
        let changed = [
            a.bind != b.bind,
            a.port != b.port,
            a.allowed_hosts != b.allowed_hosts,
            a.base_path != b.base_path,
            a.trusted_proxies != b.trusted_proxies,
            a.db_readers != b.db_readers,
            self.limits.max_blob_bytes != new.limits.max_blob_bytes,
        ];
        (RESTART_ONLY.iter().zip(changed))
            .filter_map(|(key, changed)| changed.then_some(*key))
            .collect()
    }

    /// `new` with the values of [`RESTART_ONLY`] taken from `self`: what a reload puts
    /// in force.
    pub fn reloaded(&self, mut new: Self) -> Self {
        new.server = self.server.clone();
        new.limits.max_blob_bytes = self.limits.max_blob_bytes;
        // The read pool keeps its size until a restart.
        if let Some(machine) = new.machine.as_mut() {
            machine.db_readers = self.auto().db_readers;
        }
        new
    }

    /// Every setting as `(dotted key, value)` in the order of the file, the values in
    /// TOML syntax (`"invite"`, `16`, `["127.0.0.1"]`).
    pub fn settings(&self) -> Vec<(String, String)> {
        let text = toml::to_string(self).unwrap_or_default();
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (section, item) in doc.iter() {
            let Some(table) = item.as_table() else {
                continue;
            };
            for (key, value) in table.iter() {
                let value = value
                    .as_value()
                    .map(|v| v.clone().decorated("", "").to_string())
                    .unwrap_or_default();
                out.push((format!("{section}.{key}"), value));
            }
        }
        out
    }

    /// The settings as one line for the log: `server.port=8743 libraries.max_members=16 …`.
    pub fn log_line(&self) -> String {
        (self.settings().iter())
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The dotted keys set in the hub.toml text `text` (those not set have their
/// defaults); empty when the text does not parse.
pub fn keys_in(text: &str) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();
    if let Ok(doc) = text.parse::<toml_edit::DocumentMut>() {
        for (section, item) in doc.iter() {
            if let Some(table) = item.as_table_like() {
                for (key, _) in table.iter() {
                    keys.insert(format!("{section}.{key}"));
                }
            }
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<HubConfig> {
        HubConfig::from_toml(text, Path::new("hub.toml"))
    }

    /// V3 Phase 58: a hub has one name for other hubs, or exchanges nothing and says so.
    #[test]
    fn the_name_for_other_hubs_is_clear_or_nothing_is_exchanged() {
        let warned = |config: &HubConfig, text: &str| {
            let warnings = config.warnings();
            assert_eq!(
                warnings.iter().any(|w| w.contains(text)),
                config.network_name().is_none() || text.contains("cannot reach"),
                "{warnings:?}"
            );
        };
        let nothing = "nothing is exchanged with other hubs";
        for (text, name) in [
            (
                "[server]\nallowed_hosts = [\"Hub.Example.org\"]",
                Some("hub.example.org"),
            ),
            (
                "[server]\nallowed_hosts = [\"a.example\", \"b.example\"]",
                None,
            ),
            (
                "[server]\nallowed_hosts = [\"a.example\", \"b.example\"]\n[network]\nname = \"B.example\"",
                Some("b.example"),
            ),
            (
                "[server]\nallowed_hosts = [\"a.example\"]\nbase_path = \"/hub\"",
                None,
            ),
            ("[server]\nallowed_hosts = [\"a.example:443\"]", None),
        ] {
            let config = parse(text).unwrap();
            assert_eq!(config.network_name().as_deref(), name, "{text}");
            warned(&config, nothing);
        }
        let off = "[server]\nallowed_hosts = [\"a.example\"]\n[network]\nexchange = \"off\"";
        let off = parse(off).unwrap();
        assert_eq!(off.network_name(), None);
        assert!(!off.warnings().iter().any(|w| w.contains(nothing)));
        assert_eq!(HubConfig::default().network_name(), None);
        let other = "[server]\nallowed_hosts = [\"a.example\"]\n[network]\nname = \"b.example\"";
        warned(&parse(other).unwrap(), "other hubs cannot reach this one");
        for wrong in [
            "name = \"a b\"",
            "name = \"a.example:443\"",
            "private_peers = [\"http://a\"]",
        ] {
            assert!(parse(&format!("[network]\n{wrong}")).is_err(), "{wrong}");
        }
    }

    /// Phase A: a machine limit is a number or `"auto"` (the default).
    #[test]
    fn machine_limits_take_a_number_or_auto() {
        assert_eq!(HubConfig::default().server.db_readers, Auto::Auto);
        let set = parse("[server]\ndb_readers = 6").unwrap();
        assert_eq!(set.server.db_readers, Auto::Value(6));
        let auto = parse("[server]\ndb_readers = \"auto\"").unwrap();
        assert_eq!(auto.server.db_readers, Auto::Auto);
        let message = parse("[server]\ndb_readers = \"many\"")
            .unwrap_err()
            .to_string();
        assert!(message.contains("auto"), "{message}");
        let settings: std::collections::HashMap<_, _> = set.settings().into_iter().collect();
        assert_eq!(settings["server.db_readers"], "6");
        let settings: std::collections::HashMap<_, _> = auto.settings().into_iter().collect();
        assert_eq!(settings["server.db_readers"], "\"auto\"");
        assert_eq!(
            HubConfig::default().restart_only_changes(&set),
            ["server.db_readers"]
        );
    }

    #[test]
    fn password_parameters_are_read() {
        let config = parse("[passwords]\nmemory_kib = 65536\niterations = 3").unwrap();
        assert_eq!(config.passwords.memory_kib, 65536);
    }

    #[test]
    fn default_template_parses_to_the_default_config() {
        assert_eq!(parse(DEFAULT_HUB_TOML).unwrap(), HubConfig::default());
        assert_eq!(parse("").unwrap(), HubConfig::default());
    }

    #[test]
    fn invalid_values_name_their_key() {
        let key = |text: &str| match parse(text).unwrap_err() {
            Error::InvalidConfig { error, .. } => error.key,
            other => panic!("expected InvalidConfig, got {other:?}"),
        };
        assert_eq!(key("[server]\nport = 0"), "server.port");
        assert_eq!(key("[server]\ndb_readers = 0"), "server.db_readers");
        assert_eq!(key("[server]\ndb_readers = 33"), "server.db_readers");
        assert_eq!(key("[server]\nbase_path = \"/a/../b\""), "server.base_path");
        assert_eq!(
            key("[server]\nallowed_hosts = [\"a/b\"]"),
            "server.allowed_hosts"
        );
        assert_eq!(
            key("[server]\ntrusted_proxies = [\"localhost\"]"),
            "server.trusted_proxies"
        );
        assert_eq!(key("[libraries]\ninvite_days = 0"), "libraries.invite_days");
        assert_eq!(
            key("[libraries]\nmember_invite_max_days = 0"),
            "libraries.member_invite_max_days"
        );
        assert_eq!(
            key("[passwords]\nmemory_kib = 19455"),
            "passwords.memory_kib"
        );
        assert_eq!(key("[passwords]\niterations = 1"), "passwords.iterations");
        assert_eq!(
            key("[lending]\naccess_request_days = 0"),
            "lending.access_request_days"
        );
        assert_eq!(
            key("[lending]\nmax_record_bytes = 3071"),
            "lending.max_record_bytes"
        );
        assert_eq!(
            key("[lending]\nbook_requests_per_day = 0"),
            "lending.book_requests_per_day"
        );
        assert_eq!(
            key("[lending]\nbook_request_days = 31"),
            "lending.book_request_days"
        );
        assert_eq!(
            key("[lending]\nmax_lent_copy_days = 0"),
            "lending.max_lent_copy_days"
        );
        assert_eq!(
            key("[lending]\nmax_mailbox_bytes = 4000"),
            "lending.max_mailbox_bytes"
        );
        assert_eq!(
            key("[lending]\ngrant_reply_days = 30"),
            "lending.grant_reply_days"
        );
        assert_eq!(
            key("[mail]\nmax_letter_bytes = 100"),
            "mail.max_letter_bytes"
        );
        assert_eq!(key("[mail]\nquota_percent = 0"), "mail.quota_percent");
        assert_eq!(
            key("[mail]\nlibrary_reply_days = 0"),
            "mail.library_reply_days"
        );
        assert_eq!(key("[mail]\ngroup_members = 1"), "mail.group_members");
        assert_eq!(key("[mail]\ngroup_members = 65"), "mail.group_members");
        // More people make a longer invite: the letters must be large enough.
        assert_eq!(key("[mail]\ngroup_members = 64"), "mail.group_members");
        let large = "[mail]\ngroup_members = 64\nmax_letter_bytes = 32768";
        assert_eq!(parse(large).unwrap().mail.group_members, 64);
        // Up to 20 any letter size is taken, as before.
        assert!(parse("[mail]\nmax_letter_bytes = 1024").is_ok());
        assert_eq!(HubConfig::default().libraries.max_members, 16);
        assert!(parse("[libraries]\nmax_members = 64").is_ok());
        assert_eq!(
            key("[operator]\nterms_file = \"../etc/passwd\""),
            "operator.terms_file"
        );
        assert_eq!(key("[operator]\nname = \"a\\nb\""), "operator.name");
        assert_eq!(
            key(&format!("[operator]\ncontact = \"{}\"", "x".repeat(201))),
            "operator.contact"
        );
        assert_eq!(
            key("[limits]\nmax_blob_bytes = 10"),
            "limits.max_blob_bytes"
        );
        assert_eq!(
            key("[limits]\nrequests_per_minute = 0"),
            "limits.requests_per_minute"
        );
        assert_eq!(
            key("[limits]\npublic_requests_per_hour = 0"),
            "limits.public_requests_per_hour"
        );
        assert_eq!(key("[libraries]\nmax_members = 0"), "libraries.max_members");
        assert_eq!(
            key("[libraries]\nmax_members = 65"),
            "libraries.max_members"
        );
        assert_eq!(
            key("[operator]\nterms_version = \"a\\tb\""),
            "operator.terms_version"
        );
        assert_eq!(key("[watch]\nstorage_percent = 0"), "watch.storage_percent");
        assert_eq!(
            key("[watch]\nstorage_percent = 101"),
            "watch.storage_percent"
        );
        assert_eq!(key("[watch]\nmailbox_percent = 0"), "watch.mailbox_percent");
        assert_eq!(
            key("[libraries]\nregistration_pow = 25"),
            "libraries.registration_pow"
        );
        assert_eq!(
            key("[libraries]\nprobation_max_members = 0"),
            "libraries.probation_max_members"
        );
        assert!(matches!(
            parse("[libraries]\nregistration = \"shut\"").unwrap_err(),
            Error::ConfigSyntax { .. }
        ));
        let closed = parse("[libraries]\nregistration = \"closed\"").unwrap();
        assert_eq!(closed.libraries.registration, Registration::Closed);
    }

    #[test]
    fn unknown_keys_are_refused_and_named() {
        let message = match parse("[server]\nprot = 1\n[post]\nx = 2\n").unwrap_err() {
            Error::ConfigSyntax { message, .. } => message,
            other => panic!("expected ConfigSyntax, got {other:?}"),
        };
        assert!(message.contains("`post`"), "{message}");
        assert!(message.contains("`server.prot`"), "{message}");
    }

    #[test]
    fn contradicting_caps_are_refused() {
        let key = |text: &str| match parse(text).unwrap_err() {
            Error::InvalidConfig { error, .. } => error.key,
            other => panic!("expected InvalidConfig, got {other:?}"),
        };
        assert_eq!(
            key("[limits]\nmax_held_calls = 1\nmax_held_calls_per_token = 2"),
            "limits.max_held_calls_per_token"
        );
        assert_eq!(
            key("[limits]\nmax_total_bytes = 2048\n[quotas]\nmax_bytes = 4096"),
            "quotas.max_bytes"
        );
        assert_eq!(
            key("[limits]\nmax_total_bytes = 2048\nmax_blob_bytes = 4096"),
            "limits.max_blob_bytes"
        );
        assert_eq!(
            key("[quotas]\nmax_bytes = 2048\n[limits]\nmax_blob_bytes = 4096"),
            "limits.max_blob_bytes"
        );
        assert_eq!(
            key("[libraries]\nprobation_max_bytes = 2048\n[limits]\nmax_blob_bytes = 4096"),
            "limits.max_blob_bytes"
        );
        parse("[libraries]\nprobation_days = 0\nprobation_max_bytes = 2048\n[limits]\nmax_blob_bytes = 4096")
            .unwrap();
        // 0 is no limit, never a contradiction.
        parse("[limits]\nmax_total_bytes = 0\nmax_blob_bytes = 1024\n[quotas]\nmax_bytes = 4096\n")
            .unwrap();
        parse("[limits]\nmax_held_calls = 0\nmax_held_calls_per_token = 0\n").unwrap();
    }

    /// Phase A, decision 9: `auto` takes the machine's value, a number always wins,
    /// a hub.toml of 0.27 (numbers only) keeps its numbers, and a reload that finds
    /// more disk raises `max_total_bytes` while the read pool keeps its size.
    #[test]
    fn auto_values_come_from_the_machine_and_numbers_win() {
        use super::super::machine::Machine;
        let gib = 1u64 << 30;
        let vps = Machine {
            cpus: 2,
            memory: Some(4 * gib),
            disk_free: Some(10 * gib),
            open_files: Some(65_536),
        };
        let mut auto = parse("").unwrap();
        assert_eq!(
            auto.max_held_calls(),
            4096,
            "before resolving: today's defaults"
        );
        assert_eq!(auto.max_total_bytes(), 0);
        auto.resolve(&vps, 0);
        assert_eq!(auto.max_held_calls(), 10_000);
        assert_eq!(auto.max_total_bytes(), 7 * gib);
        assert_eq!(auto.db_readers(), 4);
        let line = auto.machine_line();
        assert!(
            line.contains("limits.max_held_calls=10000 (auto: 2 CPUs, 4.0 GiB, 65536 files"),
            "{line}"
        );
        let mut old = parse(
            "[server]\ndb_readers = 3\n[limits]\nmax_held_calls = 4096\nmax_total_bytes = 0\n",
        )
        .unwrap();
        old.resolve(&vps, 0);
        assert_eq!(
            (
                old.max_held_calls(),
                old.max_total_bytes(),
                old.db_readers()
            ),
            (4096, 0, 3)
        );
        assert!(
            old.machine_line()
                .contains("limits.max_total_bytes=0 (set)")
        );
        // A bigger disk at the reload; the readers stay until a restart.
        let mut new = parse("").unwrap();
        new.resolve(
            &Machine {
                cpus: 8,
                disk_free: Some(100 * gib),
                ..vps
            },
            0,
        );
        let reloaded = auto.reloaded(new);
        assert_eq!(reloaded.max_total_bytes(), 70 * gib);
        assert_eq!(reloaded.db_readers(), 4);
        // An `auto` value below a number set is a warning, not an error.
        let mut tight = parse("[quotas]\nmax_bytes = 107374182400\n").unwrap();
        tight.resolve(&vps, 0);
        let warnings = tight.warnings();
        assert!(
            warnings.iter().any(|w| w.contains("one library's quota")),
            "{warnings:?}"
        );
        let mut notes = parse("[quotas]\nmax_bytes = 268435456\n").unwrap();
        notes.resolve(&vps, 0);
        assert!(notes.suggestions()[0].contains("about 28 libraries"));
    }

    #[test]
    fn an_open_hub_without_caps_is_warned_about() {
        let open = parse("[libraries]\nregistration = \"open\"\n").unwrap();
        let warnings = open.warnings();
        assert!(warnings[0].contains("max_libraries"), "{warnings:?}");
        assert!(warnings[1].contains("max_total_bytes"), "{warnings:?}");
        let capped = parse(
            "[libraries]\nregistration = \"open\"\nmax_libraries = 10\n\
             [limits]\nmax_total_bytes = 1073741824\n",
        )
        .unwrap();
        assert!(capped.warnings().is_empty());
        let free = parse(
            "[libraries]\nregistration = \"open\"\nmax_libraries = 10\nregistration_pow = 0\n\
             new_libraries_per_hour = 0\n[limits]\nmax_total_bytes = 1073741824\n",
        )
        .unwrap();
        let warnings = free.warnings();
        assert!(warnings[0].contains("registration_pow"), "{warnings:?}");
        assert!(
            warnings[1].contains("new_libraries_per_hour"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_reload_keeps_the_restart_only_keys() {
        let old = HubConfig::default();
        let new = parse(
            "[server]\nport = 9000\n[limits]\nmax_blob_bytes = 2048\nrequests_per_minute = 5\n",
        )
        .unwrap();
        assert_eq!(
            old.restart_only_changes(&new),
            ["server.port", "limits.max_blob_bytes"]
        );
        let reloaded = old.reloaded(new);
        assert_eq!(reloaded.server.port, DEFAULT_HUB_PORT);
        assert_eq!(reloaded.limits.max_blob_bytes, DEFAULT_MAX_BLOB_BYTES);
        assert_eq!(reloaded.limits.requests_per_minute, 5);
        assert!(old.restart_only_changes(&reloaded).is_empty());
    }

    #[test]
    fn settings_are_listed_in_file_order_with_their_source() {
        let settings = HubConfig::default().settings();
        assert_eq!(
            settings[0],
            ("server.bind".to_owned(), "\"127.0.0.1\"".to_owned())
        );
        let keys: Vec<&str> = settings.iter().map(|(k, _)| k.as_str()).collect();
        for key in RESTART_ONLY {
            assert!(keys.contains(key), "{key}");
        }
        assert!(keys.contains(&"libraries.max_members"));
        assert!(keys.contains(&"watch.refusals_per_hour"));
        assert!(keys.contains(&"watch.mailbox_percent"));
        // Every key the default file names is listed, and nothing else.
        let named = keys_in(DEFAULT_HUB_TOML);
        assert_eq!(named, keys.iter().map(|k| (*k).to_owned()).collect());
        let line = HubConfig::default().log_line();
        assert!(line.contains("libraries.max_members=16"), "{line}");
    }

    #[test]
    fn base_path_is_normalized() {
        let config = parse("[server]\nbase_path = \"hub/\"").unwrap();
        assert_eq!(config.server.base_path, "/hub");
        assert_eq!(config.server.as_server_config().base_path, "/hub");
    }

    #[test]
    fn the_file_is_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.toml");
        assert!(HubConfig::create_default(&path).unwrap());
        assert!(!HubConfig::create_default(&path).unwrap());
        assert_eq!(HubConfig::load(&path).unwrap(), HubConfig::default());
    }
}
