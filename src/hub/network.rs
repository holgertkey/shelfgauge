//! Exchange between hubs (V3 Phase 58, concept decisions 5 and 6): this hub's name and
//! key, the other hubs it knows (**peers**) and the signed calls between them.
//!
//! - **The name** ([`HubConfig::network_name`]) is the right part of the addresses of
//!   this hub's people; without one the hub exchanges nothing.
//! - **The key** (Ed25519, `network_key`) is made once and published with the name in
//!   `GET /api/info` (`info`). A peer's key is read there over HTTPS at the first
//!   contact and **pinned** (`peers`). Another key there later stops all exchange with
//!   that hub, both ways, until the operator runs `hub peers forget-key`.
//! - **A call** is `POST /api/hub/forward` (`receive`): an [`Envelope`] as JSON, the
//!   signature over the raw body in [`SIGNATURE_HEADER`]. It names the sending and the
//!   receiving hub and the time; the receiver is the only one who could replay it, and
//!   every operation may be repeated. A bad signature refuses that call only (anyone can
//!   write junk in a hub's name) and makes this hub read the peer's key again, at most
//!   once an hour. No answer is ever `401`: that status is about people's tokens.
//! - **Outgoing calls** (`HubState::forward`) go to a host some person typed, so they
//!   are guarded: HTTPS on port 443 of a DNS name, no proxy, no redirects, small
//!   answers, only public addresses (checked in the resolver, whose addresses are the
//!   ones connected to), few at once. `[network] private_peers` names hubs exempt from
//!   the port and address rules (tests, a home network); on loopback they are called
//!   over plain HTTP.
//! - There is no queue: a peer that does not answer gives [`HubError::PeerUnreachable`],
//!   which means *unknown*, and the caller repeats.
//!
//! Never logged: the key's seed, and which person's call goes to which hub.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelfgauge_core::address::normalize_hub;
use shelfgauge_core::crypto::{PUBLIC_KEY_LEN, SIGNATURE_LEN, SignLabel, SigningKey, sign, verify};
use tokio::sync::Semaphore;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use super::config::{Exchange, HubConfig};
use super::limits::WindowLimiter;
use super::{HubError, HubState};

/// The version of the calls between hubs.
pub const FORWARD_VERSION: u32 = 1;

/// The route of the calls between hubs.
pub const FORWARD_PATH: &str = "/api/hub/forward";

/// The header with the signature over the raw body (base64url).
pub const SIGNATURE_HEADER: &str = "x-shelfgauge-signature";

/// The largest body of a call.
pub const FORWARD_BODY_LIMIT: usize = 128 * 1024;

/// The largest answer read from another hub (a library's card and its key changes).
const MAX_ANSWER: u64 = 256 * 1024;

/// How far a call's time may be from this hub's clock (seconds).
const MAX_SKEW: u64 = 600;

/// A peer's key is read again before a call when it was last read this long ago
/// (seconds).
const RECHECK_AFTER: i64 = 86_400;

/// The time limit of one call to another hub.
const CALL_TIMEOUT: Duration = Duration::from_secs(7);

/// How long a call waits for its turn.
const TURN_TIMEOUT: Duration = Duration::from_secs(3);

/// Calls to other hubs at once: all together, and to one hub.
const CALLS_AT_ONCE: usize = 16;
const CALLS_PER_PEER: usize = 2;

/// Reads of a stranger's `/api/info` at once (apart from our own people's calls).
const STRANGERS_AT_ONCE: usize = 4;

/// First contacts and bad signatures per client address and hour.
const DOUBTFUL_PER_HOUR: u32 = 60;

/// First contacts per day by one account, and by strangers at one client address.
const FIRST_CONTACTS: u32 = 20;

/// Lookups of other hubs per day and client address that find nothing: however many
/// names a hub has, it does not guess handles. (Its own people have
/// `[lookup] unknown_per_day` each at home.)
const UNKNOWN_PER_DAY: u32 = 200;

/// Withdrawals from mailboxes of other hubs per account and day: apart from
/// `requests_per_account_per_day`, so a used-up day holds up no withdrawal.
const WITHDRAWALS_PER_DAY: u32 = 200;

/// The calls of a hub that bring nothing new (answers, withdrawals, the ends of tokens)
/// have an allowance of their own a day, this many times `requests_per_peer_per_day`: a
/// used-up day holds up no removal.
const OTHER_CALLS: u32 = 10;

/// The operation that looks up a library (the others: [`super::remote`]).
pub(super) const LOOKUP: &str = "lookup";

/// What one hub sends another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// [`FORWARD_VERSION`].
    pub v: u32,
    /// The sending hub's name.
    pub from: String,
    /// The receiving hub's name.
    pub to: String,
    /// When it was signed (Unix seconds).
    pub at: i64,
    /// The operation.
    pub op: String,
    /// The operation's fields.
    pub body: Value,
}

/// The body of the operation `lookup`: a library of the receiving hub. It does not say
/// who asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LookupOp {
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u32>,
}

/// `network` of `GET /api/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Published {
    v: u32,
    name: String,
    generation: u32,
    public: String,
}

/// A hub's public key as published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeerKey {
    generation: u32,
    public: [u8; PUBLIC_KEY_LEN],
}

/// The operator's word on a hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Exchange with it, also when `[network] exchange` is `listed`.
    Allow,
    /// No exchange with it.
    Deny,
}

impl Rule {
    /// As stored and shown: `allow` or `deny`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "allow" => Some(Self::Allow),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// Another hub as this one knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// The internal number.
    pub id: i64,
    /// Its name.
    pub name: String,
    /// The pinned public key (`None`: not contacted yet, or forgotten).
    pub public: Option<[u8; PUBLIC_KEY_LEN]>,
    /// The operator's rule, if any.
    pub rule: Option<Rule>,
    /// When its key was read last.
    pub checked_at: Option<i64>,
    /// When another key than the pinned one was found (the exchange is stopped).
    pub changed_at: Option<i64>,
    /// That other key.
    pub seen: Option<[u8; PUBLIC_KEY_LEN]>,
    /// Calls sent to it.
    pub sent: i64,
    /// Calls accepted from it.
    pub received: i64,
    /// The last of them.
    pub last_at: Option<i64>,
}

/// What is known of a hub before a call.
struct Held {
    peer: Option<Peer>,
    /// The rule that holds for it: its own, else a `deny` of a domain above its name.
    rule: Option<Rule>,
}

impl Held {
    /// Whether `config` and the operator's rule let this hub exchange with it.
    fn admitted(&self, config: &HubConfig) -> bool {
        match self.rule {
            Some(Rule::Deny) => false,
            Some(Rule::Allow) => true,
            None => config.network.exchange == Exchange::Open,
        }
    }

    /// The peer, if its key is pinned.
    fn pinned(&self) -> Option<&Peer> {
        self.peer.as_ref().filter(|p| p.public.is_some())
    }
}

/// `text` as the name of a hub: [`normalize_hub`], without the port 443 (browsers leave
/// it out) and leading zeros of a port, so that a hub has one name.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::network::hub_name;
///
/// assert_eq!(hub_name("Hub.Example.org").as_deref(), Some("hub.example.org"));
/// assert_eq!(hub_name("hub.example.org:443"), None);
/// ```
pub fn hub_name(text: &str) -> Option<String> {
    normalize_hub(text).filter(|name| {
        name.rsplit_once(':')
            .is_none_or(|(_, port)| port != "443" && !port.starts_with('0'))
    })
}

/// Makes the hub's signing key if it has none.
pub(super) fn ensure_key(conn: &Connection) -> Result<(), HubError> {
    let has: bool = conn.query_row("SELECT EXISTS (SELECT 1 FROM network_key)", [], |r| {
        r.get(0)
    })?;
    if !has {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed)
            .map_err(|e| crate::storage::StorageError::Random(e.to_string()))?;
        conn.execute(
            "INSERT OR IGNORE INTO network_key (id, generation, seed) VALUES (1, 1, ?1)",
            [seed.as_slice()],
        )?;
    }
    Ok(())
}

fn own_key(conn: &Connection) -> Result<(u32, SigningKey), HubError> {
    let (generation, seed): (u32, [u8; 32]) = conn.query_row(
        "SELECT generation, seed FROM network_key WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((generation, SigningKey::from_seed(seed)))
}

const PEER: &str = "SELECT id, name, public, rule, checked_at, changed_at, sent, received, last_at,
            seen
     FROM peers";

fn peer_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Peer> {
    Ok(Peer {
        id: r.get(0)?,
        name: r.get(1)?,
        public: r.get(2)?,
        rule: r
            .get::<_, Option<String>>(3)?
            .and_then(|rule| Rule::parse(&rule)),
        checked_at: r.get(4)?,
        changed_at: r.get(5)?,
        sent: r.get(6)?,
        received: r.get(7)?,
        last_at: r.get(8)?,
        seen: r.get(9)?,
    })
}

fn peer(conn: &Connection, name: &str) -> Result<Option<Peer>, HubError> {
    Ok(conn
        .prepare_cached(&format!("{PEER} WHERE name = ?1"))?
        .query_row([name], peer_row)
        .optional()?)
}

/// The hub `name` with the rule that holds for it.
fn held(conn: &Connection, name: &str) -> Result<Held, HubError> {
    let peer = peer(conn, name)?;
    let mut rule = peer.as_ref().and_then(|p| p.rule);
    let mut above = host_of(name);
    while rule.is_none()
        && let Some((_, parent)) = above.split_once('.')
    {
        let denied: bool = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM peers WHERE name = ?1 AND rule = 'deny')",
            )?
            .query_row([parent], |r| r.get(0))?;
        rule = denied.then_some(Rule::Deny);
        above = parent;
    }
    Ok(Held { peer, rule })
}

/// The public part of this hub's own key.
pub(super) fn own_public(conn: &Connection) -> Result<[u8; PUBLIC_KEY_LEN], HubError> {
    Ok(own_key(conn)?.1.public())
}

/// The hubs this one knows, by name.
pub(super) fn peers(conn: &Connection) -> Result<Vec<Peer>, HubError> {
    let mut stmt = conn.prepare(&format!("{PEER} ORDER BY name"))?;
    let rows = stmt.query_map([], peer_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Sets the operator's `rule` for the hub `name`; whether it changed.
pub(super) fn set_rule(conn: &Connection, name: &str, rule: Rule) -> Result<bool, HubError> {
    Ok(conn.execute(
        "INSERT INTO peers (name, rule) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET rule = excluded.rule WHERE rule IS NOT excluded.rule",
        params![name, rule.as_str()],
    )? > 0)
}

/// Forgets the pinned key of the hub `name`: the next contact pins the one it
/// publishes then. Whether there was one.
pub(super) fn forget_key(conn: &Connection, name: &str) -> Result<bool, HubError> {
    Ok(conn.execute(
        "UPDATE peers SET public = NULL, generation = NULL, checked_at = NULL,
                          changed_at = NULL, seen = NULL
         WHERE name = ?1 AND public IS NOT NULL",
        [name],
    )? > 0)
}

/// Keeps what the hub `name` published at `now`: pins the first key, notes another one
/// (`changed_at`). The peer, and whether its key was pinned now.
fn note_key(
    conn: &mut Connection,
    name: &str,
    key: &PeerKey,
    now: i64,
) -> Result<(Peer, bool), HubError> {
    let tx = conn.transaction()?;
    let held = peer(&tx, name)?;
    let pinned = held.as_ref().is_none_or(|p| p.public.is_none());
    if pinned {
        tx.execute(
            "INSERT INTO peers (name, generation, public, checked_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (name) DO UPDATE SET generation = excluded.generation,
               public = excluded.public, checked_at = excluded.checked_at, changed_at = NULL,
               seen = NULL",
            params![name, key.generation, key.public.as_slice(), now],
        )?;
    } else if held.is_some_and(|p| p.public == Some(key.public)) {
        tx.execute(
            "UPDATE peers SET checked_at = ?2 WHERE name = ?1",
            params![name, now],
        )?;
    } else {
        tx.execute(
            "UPDATE peers SET checked_at = ?2, changed_at = coalesce(changed_at, ?2),
                              seen = ?3
             WHERE name = ?1",
            params![name, now, key.public.as_slice()],
        )?;
    }
    let peer = peer(&tx, name)?.ok_or(HubError::NotFound)?;
    tx.commit()?;
    Ok((peer, pinned))
}

/// Whether `ip` is an address of the public internet: what another hub may have.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

/// Only global unicast (`2000::/3`), without the ranges that carry an IPv4 address
/// (6to4, Teredo) or are for documentation. IPv4-mapped, NAT64, unique local,
/// link-local, multicast and loopback addresses are outside it.
fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] & 0xe000 == 0x2000
        && s[0] != 0x2002
        && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

/// Resolves names as usual and leaves out every address that is not public.
#[derive(Debug, Default)]
struct PublicOnly(DefaultResolver);

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for addr in found.iter().filter(|a| is_public(a.ip())) {
            public.push(*addr);
        }
        if public.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(public)
    }
}

/// The host of a hub's name (without the port).
fn host_of(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(host, _)| host)
}

/// The base URL of the hub `name`; `None` for a name no public hub has: an IP address,
/// a name without a dot, or one with a port. A `private` hub may have those, and on
/// loopback is called over plain HTTP.
fn peer_url(name: &str, private: bool) -> Option<String> {
    let host = host_of(name);
    if private {
        let loopback =
            host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        return Some(format!(
            "{}://{name}",
            if loopback { "http" } else { "https" }
        ));
    }
    // A last label of digits only is an IPv4 address in one of its spellings.
    let last = host.rsplit('.').next().unwrap_or(host);
    let dns = host.contains('.') && !last.bytes().all(|b| b.is_ascii_digit());
    (dns && host == name).then(|| format!("https://{name}"))
}

/// A call that gave no usable answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Failed;

/// An HTTP answer of another hub.
struct Answer {
    status: StatusCode,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

/// The calls to other hubs: the agents and the turns.
#[derive(Debug)]
pub(super) struct Network {
    public: ureq::Agent,
    private: ureq::Agent,
    turns: Arc<Semaphore>,
    strangers: Arc<Semaphore>,
    per_peer: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// This hub's key as published, once read (it never changes while the hub runs).
    own: std::sync::OnceLock<(u32, String)>,
    /// Calls of our people to other hubs, per account (a library: its negative id) and
    /// day.
    pub by_account: WindowLimiter<i64>,
    /// Letters and looks for a mail key of a library to other hubs, whatever came of them,
    /// per library and day: `[mail] library_letters_per_day`.
    pub library_calls: WindowLimiter<i64>,
    /// Lookups and new records of a hub (its number in `peers`) and day.
    pub by_peer: WindowLimiter<i64>,
    /// The other calls of a hub ([`OTHER_CALLS`]) and day.
    others: WindowLimiter<i64>,
    /// New records of one person of another hub (the hub's number and the account's id
    /// there) and day: `[lending] access_requests_per_day`, as for our own people.
    pub remote_requests: WindowLimiter<(i64, [u8; 16])>,
    /// Letters of one person of another hub, and of one library there with its people, a
    /// day: `[mail] letters_per_day` and `library_letters_per_day`, as for our own.
    pub remote_letters: WindowLimiter<(i64, [u8; 16])>,
    pub remote_library_letters: WindowLimiter<(i64, [u8; 16])>,
    /// Withdrawals per account and day.
    pub withdrawals: WindowLimiter<i64>,
    /// Hubs met for the first time per day: 0 by our own people, 1 by calls to us.
    new_peers: WindowLimiter<i64>,
    /// First contacts per account and per client address of a stranger, a day: nobody
    /// uses up `new_peers` alone (one domain has any number of names).
    first_by_account: WindowLimiter<i64>,
    first_by_client: WindowLimiter,
    /// Lookups that found nothing, per calling hub's address and day.
    pub unknown: WindowLimiter,
    /// First contacts and bad signatures per client address and hour.
    doubtful: WindowLimiter,
    /// Re-reads of a hub's key after a bad signature, per hub and hour.
    rechecks: WindowLimiter<i64>,
}

const HOUR: Duration = Duration::from_secs(3600);

fn others_per_day(config: &HubConfig) -> u32 {
    (config.network.requests_per_peer_per_day).saturating_mul(OTHER_CALLS)
}

impl Network {
    pub fn new(config: &HubConfig) -> Self {
        let settings = || {
            let tls = ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build();
            ureq::Agent::config_builder()
                .tls_config(tls)
                // A proxy of the environment would resolve the name itself, past the
                // check of the addresses.
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(CALL_TIMEOUT))
                .user_agent(format!("shelfgauge/{}", crate::VERSION))
                .build()
        };
        let day = super::limits::DAY;
        Self {
            public: ureq::Agent::with_parts(
                settings(),
                DefaultConnector::default(),
                PublicOnly::default(),
            ),
            private: settings().new_agent(),
            turns: Arc::new(Semaphore::new(CALLS_AT_ONCE)),
            strangers: Arc::new(Semaphore::new(STRANGERS_AT_ONCE)),
            per_peer: Mutex::default(),
            own: std::sync::OnceLock::new(),
            by_account: WindowLimiter::new(config.network.requests_per_account_per_day, day),
            library_calls: WindowLimiter::new(config.mail.library_letters_per_day, day),
            by_peer: WindowLimiter::new(config.network.requests_per_peer_per_day, day),
            others: WindowLimiter::new(others_per_day(config), day),
            remote_requests: WindowLimiter::new(config.lending.access_requests_per_day, day),
            remote_letters: WindowLimiter::new(config.mail.letters_per_day, day),
            remote_library_letters: WindowLimiter::new(config.mail.library_letters_per_day, day),
            withdrawals: WindowLimiter::new(WITHDRAWALS_PER_DAY, day),
            new_peers: WindowLimiter::new(config.network.new_peers_per_day, day),
            first_by_account: WindowLimiter::new(FIRST_CONTACTS, day),
            first_by_client: WindowLimiter::new(FIRST_CONTACTS, day),
            unknown: WindowLimiter::new(UNKNOWN_PER_DAY, day),
            doubtful: WindowLimiter::new(DOUBTFUL_PER_HOUR, HOUR),
            rechecks: WindowLimiter::new(1, HOUR),
        }
    }

    /// Takes the limits of a reloaded `config`.
    pub fn set_limits(&self, config: &HubConfig) {
        let network = &config.network;
        (self.by_account).set_limit(network.requests_per_account_per_day);
        (self.library_calls).set_limit(config.mail.library_letters_per_day);
        self.by_peer.set_limit(network.requests_per_peer_per_day);
        self.others.set_limit(others_per_day(config));
        (self.remote_requests).set_limit(config.lending.access_requests_per_day);
        (self.remote_letters).set_limit(config.mail.letters_per_day);
        (self.remote_library_letters).set_limit(config.mail.library_letters_per_day);
        self.new_peers.set_limit(network.new_peers_per_day);
    }

    /// The turns of calls to the hub `name`; those nobody holds are dropped.
    fn turns_of(&self, name: &str) -> Arc<Semaphore> {
        let mut map = self.per_peer.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, turns| Arc::strong_count(turns) > 1);
        Arc::clone(
            map.entry(name.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(CALLS_PER_PEER))),
        )
    }
}

/// Who makes this hub call another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// One of its own people (the account's number).
    Us(i64),
    /// A call to this hub in the other's name, from this client address.
    Stranger(Option<IpAddr>),
}

impl HubState {
    /// Calls `path` of the hub `name` (a GET, or a POST of `body` with its signature),
    /// in its turn, on a blocking thread. Every failure is one [`Failed`]: a person
    /// must not learn from it what answers at an address of their choice.
    async fn call_peer(
        &self,
        name: &str,
        path: &'static str,
        post: Option<(Vec<u8>, String)>,
        by: By,
    ) -> Result<Answer, Failed> {
        let network = &self.0.network;
        let private = self.config().network.is_private(name);
        let url = peer_url(name, private).ok_or(Failed)? + path;
        // A stranger's read never takes a turn our own people wait for.
        let queues = match by {
            By::Us(_) => vec![network.turns_of(name), Arc::clone(&network.turns)],
            By::Stranger(_) => vec![Arc::clone(&network.strangers)],
        };
        let turns = async {
            let mut turns = Vec::new();
            for queue in queues {
                turns.push(queue.acquire_owned().await.map_err(|_| Failed)?);
            }
            Ok(turns)
        };
        let turns = tokio::time::timeout(TURN_TIMEOUT, turns)
            .await
            .map_err(|_| Failed)??;
        let agent = if private {
            network.private.clone()
        } else {
            network.public.clone()
        };
        let run = crate::logging::in_current_span(move || {
            // Held until the call ends, also when whoever asked has gone.
            let _turns = turns;
            let response = match post {
                None => agent.get(url).call(),
                Some((body, signature)) => agent
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header(SIGNATURE_HEADER, signature)
                    .send(&body[..]),
            };
            let mut response = response.map_err(|_| Failed)?;
            let retry_after =
                (response.headers().get("retry-after")).and_then(|v| v.to_str().ok()?.parse().ok());
            let status = response.status();
            let body = (response.body_mut().with_config())
                .limit(MAX_ANSWER)
                .read_to_vec()
                .map_err(|_| Failed)?;
            Ok(Answer {
                status,
                retry_after,
                body,
            })
        });
        tokio::task::spawn_blocking(run)
            .await
            .unwrap_or(Err(Failed))
    }

    /// Reads the key the hub `name` publishes and keeps it ([`note_key`]). A hub met
    /// for the first time counts for who asked and against
    /// `[network] new_peers_per_day`, unless the operator allowed it (`held`: what is
    /// known of it).
    async fn read_peer(&self, name: &str, held: &Held, by: By) -> Result<Peer, HubError> {
        let network = &self.0.network;
        let bucket = i64::from(matches!(by, By::Stranger(_)));
        let new = held.pinned().is_none() && held.rule != Some(Rule::Allow);
        if new {
            let at = Instant::now();
            network.new_peers.check(bucket, at).map_err(|wait| {
                tracing::warn!("no more new hubs today (`network.new_peers_per_day`)");
                HubError::RateLimited(wait)
            })?;
            match by {
                By::Us(account) => network.first_by_account.begin(account, at),
                By::Stranger(client) => network.first_by_client.begin(client, at),
            }
            .map_err(HubError::RateLimited)?;
        }
        let answer = (self.call_peer(name, "/api/info", None, by).await)
            .map_err(|_| HubError::PeerUnreachable)?;
        let key = published_key(&answer, name).ok_or(HubError::PeerUnreachable)?;
        let now = self.now();
        let owned = name.to_owned();
        let (peer, pinned) = self
            .db(move |conn| note_key(conn, &owned, &key, now))
            .await?;
        // The hub is not named: the line stands in the span of the person's request.
        if pinned {
            if new {
                network.new_peers.count(bucket);
            }
            tracing::info!("the key of a hub is pinned (`shelfgauge hub peers`)");
        }
        if peer.changed_at == Some(now) {
            tracing::warn!(
                "a hub publishes another key than the pinned one; the exchange with it stops \
                 (`shelfgauge hub peers` names it)"
            );
        }
        Ok(peer)
    }

    /// Sends the operation `op` with `body` to the hub `name` for one of this hub's own
    /// people (an account, or a library as its negative number) and gives its answer. The
    /// caller has counted the call for them.
    pub(super) async fn forward(
        &self,
        name: &str,
        by: i64,
        op: &'static str,
        body: impl Serialize,
    ) -> Result<Value, HubError> {
        let peer = self.reach(name, by).await?;
        self.call(&peer, by, op, body).await
    }

    /// The hub `name` with its key pinned, read again when the last look is old;
    /// refused when this hub does not exchange with it.
    pub(super) async fn reach(&self, name: &str, by: i64) -> Result<Peer, HubError> {
        let config = self.config();
        if config.network_name().is_none() {
            return Err(HubError::PeerDenied);
        }
        let wanted = name.to_owned();
        let held = self.read(move |conn| held(conn, &wanted)).await?;
        if !held.admitted(&config) {
            return Err(HubError::PeerDenied);
        }
        let now = self.now();
        let fresh = |p: &Peer| {
            p.public.is_some() && p.checked_at.is_some_and(|at| now - at < RECHECK_AFTER)
        };
        let peer = match &held.peer {
            Some(peer) if peer.changed_at.is_some() || fresh(peer) => peer.clone(),
            _ => self.read_peer(name, &held, By::Us(by)).await?,
        };
        if peer.changed_at.is_some() {
            return Err(HubError::PeerKeyChanged);
        }
        Ok(peer)
    }

    /// [`forward`](Self::forward) to the hub [`reach`](Self::reach) found.
    pub(super) async fn call(
        &self,
        peer: &Peer,
        by: i64,
        op: &'static str,
        body: impl Serialize,
    ) -> Result<Value, HubError> {
        let own = (self.config().network_name()).ok_or(HubError::PeerDenied)?;
        let (id, now) = (peer.id, self.now());
        let envelope = Envelope {
            v: FORWARD_VERSION,
            from: own,
            to: peer.name.clone(),
            at: now,
            op: op.to_owned(),
            body: serde_json::to_value(body).map_err(std::io::Error::other)?,
        };
        let body = serde_json::to_vec(&envelope).map_err(std::io::Error::other)?;
        let (signature, body) = self
            .db(move |conn| {
                let signature = sign(&own_key(conn)?.1, SignLabel::HubStamp, &body);
                conn.execute(
                    "UPDATE peers SET sent = sent + 1, last_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                Ok((signature, body))
            })
            .await?;
        let post = Some((body, URL_SAFE_NO_PAD.encode(signature)));
        let answer = (self
            .call_peer(&peer.name, FORWARD_PATH, post, By::Us(by))
            .await)
            .map_err(|_| HubError::PeerUnreachable)?;
        read_answer(&answer)
    }
}

/// The hubs of the libraries `account` holds access to, or waits for: those its live reply
/// tokens were given to.
fn lenders_of(conn: &Connection, account: i64, now: i64) -> Result<Vec<String>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT p.name FROM reply_tokens t JOIN peers p ON p.id = t.library_peer
         WHERE t.account_id = ?1 AND t.expires_at > ?2 ORDER BY p.name",
    )?;
    let rows = stmt.query_map(params![account, now], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Reads straight from another hub (V3 Phase 59): a person's reader fetches the catalog
/// and the shared books of a library there with its read token, without this hub.
impl HubState {
    /// Whether `origin` has the form of a hub's origin, and this hub exchanges with any:
    /// it says nothing about which ones it knows.
    pub(super) fn is_hub_origin(&self, origin: &str) -> bool {
        self.config().network_name().is_some()
            && ["https://", "http://"].iter().any(|scheme| {
                (origin.strip_prefix(scheme))
                    .is_some_and(|name| hub_name(name).as_deref() == Some(name))
            })
    }

    /// Whether `origin` (the `Origin` of a browser's request) is the reader app of a hub
    /// this one exchanges with: its key is pinned and not changed. The read token alone
    /// gives the right to read; this keeps the operator's word in browsers.
    pub(super) async fn admits_reader(&self, origin: &str) -> Result<bool, HubError> {
        let config = self.config();
        let Some(name) = origin
            .split_once("://")
            .and_then(|(_, name)| hub_name(name).filter(|n| n == name))
        else {
            return Ok(false);
        };
        if config.network_name().is_none()
            || peer_url(&name, config.network.is_private(&name)).as_deref() != Some(origin)
        {
            return Ok(false);
        }
        let held = self.read(move |conn| held(conn, &name)).await?;
        Ok(held.admitted(&config) && held.pinned().is_some_and(|p| p.changed_at.is_none()))
    }

    /// The origins of the other hubs the reader of `account` may read from
    /// ([`lenders_of`]), those this hub exchanges with: the reader's Service Worker puts
    /// them into the `connect-src` of its pages.
    pub(super) async fn reads_from(&self, account: i64) -> Result<Vec<String>, HubError> {
        let (config, now) = (self.config(), self.now());
        if config.network_name().is_none() {
            return Ok(Vec::new());
        }
        self.read(move |conn| {
            let mut origins = Vec::new();
            for name in lenders_of(conn, account, now)? {
                let held = held(conn, &name)?;
                if held.admitted(&config) && held.pinned().is_some_and(|p| p.changed_at.is_none()) {
                    origins.extend(peer_url(&name, config.network.is_private(&name)));
                }
            }
            Ok(origins)
        })
        .await
    }
}

/// The key a hub's `GET /api/info` publishes, if it is a hub that exchanges and calls
/// itself `name`.
fn published_key(answer: &Answer, name: &str) -> Option<PeerKey> {
    #[derive(Deserialize)]
    struct Info {
        service: String,
        network: Option<Published>,
    }
    if answer.status != StatusCode::OK {
        return None;
    }
    let info: Info = serde_json::from_slice(&answer.body).ok()?;
    let network = info.network?;
    if info.service != "shelfgauge-hub" || network.name != name {
        return None;
    }
    Some(PeerKey {
        generation: network.generation,
        public: URL_SAFE_NO_PAD
            .decode(&network.public)
            .ok()?
            .try_into()
            .ok()?,
    })
}

/// The answer to a call, or the error it stands for. The other hub's words are not
/// passed on, only the codes known here.
fn read_answer(answer: &Answer) -> Result<Value, HubError> {
    #[derive(Deserialize)]
    struct Refusal {
        error: String,
    }
    if answer.status == StatusCode::OK {
        return serde_json::from_slice(&answer.body).map_err(|_| HubError::PeerUnreachable);
    }
    let code = serde_json::from_slice::<Refusal>(&answer.body).map(|r| r.error);
    let wait = || Duration::from_secs(answer.retry_after.unwrap_or(3600).clamp(1, 86_400));
    Err(match code.as_deref() {
        Ok("token_gone") => HubError::TokenGone,
        // About a request to a library, as this hub says it of its own.
        Ok("no_keys") => HubError::NoKeys,
        Ok("stale_keys") => HubError::StaleKeys,
        Ok("closed") => HubError::Closed,
        Ok("blocked") => HubError::Blocked,
        Ok("mailbox_full") => HubError::MailboxFull,
        Ok("request_open") => HubError::RequestOpen,
        Ok("record_id_used") => HubError::RecordIdUsed,
        Ok("sharing_off") => HubError::SharingOff,
        Ok("book_limit") => HubError::BookLimit(wait()),
        // About a letter (V3 Phase 58.2).
        Ok("not_allowed") => HubError::NotAllowed,
        Ok("no_mail_key") => HubError::NoMailKey,
        Ok("no_reply_allowance") => HubError::NoReplyAllowance,
        Ok("mail_limit") => HubError::MailLimit(wait()),
        Ok("mail_paused") => HubError::MailPaused(wait()),
        Ok("quota_exceeded") => HubError::Quota("mail"),
        Ok("too_large") => HubError::TooLarge,
        Ok("no_such_address") => HubError::NoSuchAddress,
        Ok("gone") => HubError::AddressGone,
        Ok("rate_limited") => HubError::RateLimited(wait()),
        Ok(code) if !answer.status.is_server_error() => {
            // The other hub's text: logged only when it looks like a code.
            let plain =
                code.len() <= 32 && code.bytes().all(|b| b == b'_' || b.is_ascii_lowercase());
            let code = if plain { code } else { "?" };
            tracing::warn!(
                code,
                status = answer.status.as_u16(),
                "another hub refused a call"
            );
            HubError::PeerRefused
        }
        _ => HubError::PeerUnreachable,
    })
}

/// `network` of `GET /api/info`: this hub's name and key, or `null` while it exchanges
/// nothing.
pub(super) async fn info(state: &HubState) -> Result<Value, HubError> {
    let Some(name) = state.config().network_name() else {
        return Ok(Value::Null);
    };
    let own = &state.0.network.own;
    let (generation, public) = match own.get() {
        Some(key) => key.clone(),
        None => {
            let (generation, key) = state.read(own_key).await?;
            let key = (generation, URL_SAFE_NO_PAD.encode(key.public()));
            own.get_or_init(|| key).clone()
        }
    };
    let published = Published {
        v: FORWARD_VERSION,
        name,
        generation,
        public,
    };
    Ok(json!(published))
}

/// `POST /api/hub/forward`: a call of another hub (see the module's docs). `client`
/// is the key of its address, against which first contacts and bad signatures count.
pub(super) async fn receive(
    State(state): State<HubState>,
    axum::Extension(super::api::ClientKey(client)): axum::Extension<super::api::ClientKey>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<Value>, HubError> {
    let body = body.map_err(|_| HubError::TooLarge)?;
    let config = state.config();
    let own = config.network_name().ok_or(HubError::NoExchange)?;
    // The version first: a later one may have other fields.
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    let unreadable = |_| HubError::BadRequest("not a call between hubs");
    let version: Version = serde_json::from_slice(&body).map_err(unreadable)?;
    if version.v != FORWARD_VERSION {
        return Err(HubError::Unsupported);
    }
    let call: Envelope = serde_json::from_slice(&body).map_err(unreadable)?;
    if call.to != own {
        return Err(HubError::WrongHub);
    }
    if hub_name(&call.from).as_deref() != Some(&call.from) || call.from == own {
        return Err(HubError::BadRequest("not a hub's name"));
    }
    let now = state.now();
    if now.abs_diff(call.at) > MAX_SKEW {
        return Err(HubError::WrongClock);
    }
    let signature: [u8; SIGNATURE_LEN] = (headers.get(SIGNATURE_HEADER))
        .and_then(|v| URL_SAFE_NO_PAD.decode(v.as_bytes()).ok()?.try_into().ok())
        .ok_or(HubError::BadStamp)?;
    let name = call.from.clone();
    let held = state.read(move |conn| held(conn, &name)).await?;
    if !held.admitted(&config) {
        return Err(HubError::PeerDenied);
    }
    let network = &state.0.network;
    let doubtful = || {
        let at = Instant::now();
        network.doubtful.check(client, at).map_err(|wait| {
            tracing::debug!("refused a call in a hub's name: too many doubtful ones");
            HubError::RateLimited(wait)
        })?;
        network.doubtful.count(client);
        Ok::<_, HubError>(())
    };
    let peer = match held.pinned() {
        Some(peer) => peer.clone(),
        None => {
            doubtful()?;
            let by = By::Stranger(client);
            state.read_peer(&call.from, &held, by).await?
        }
    };
    if peer.changed_at.is_some() {
        return Err(HubError::PeerKeyChanged);
    }
    let public = peer.public.ok_or(HubError::PeerUnreachable)?;
    if verify(&public, SignLabel::HubStamp, &body, &signature).is_err() {
        doubtful()?;
        // Junk in its name, or a new key: only what the hub itself publishes tells.
        if network.rechecks.begin(peer.id, Instant::now()).is_ok() {
            let _ = (state.read_peer(&call.from, &held, By::Stranger(client))).await;
        }
        return Err(HubError::BadStamp);
    }
    use super::remote::{KEEP, LETTER, MAILBOX, PERSON, RELEASE, REPLY, REVOKE, WITHDRAW};
    let allowance = match call.op.as_str() {
        LOOKUP | PERSON | MAILBOX | LETTER => &network.by_peer,
        WITHDRAW | REPLY | KEEP | RELEASE | REVOKE => &network.others,
        _ => return Err(HubError::Unsupported),
    };
    (allowance.begin(peer.id, Instant::now())).map_err(|wait| {
        tracing::debug!("refused a hub's call: its day is used up");
        HubError::RateLimited(wait)
    })?;
    state
        .db(move |conn| {
            conn.execute(
                "UPDATE peers SET received = received + 1, last_at = ?2 WHERE id = ?1",
                params![peer.id, now],
            )?;
            Ok(())
        })
        .await?;
    let from = (peer.id, call.from.as_str());
    if ![LOOKUP, PERSON].contains(&call.op.as_str()) {
        return state.carry_out(from, &call.op, call.body).await.map(Json);
    }
    (network.unknown.check(client, Instant::now())).map_err(HubError::RateLimited)?;
    let found = if call.op == PERSON {
        state.carry_out(from, PERSON, call.body).await
    } else {
        let lookup: LookupOp = serde_json::from_value(call.body)
            .map_err(|_| HubError::BadRequest("not a lookup of a library"))?;
        super::api::lookup_for_peer(&state, &own, lookup).await
    };
    if matches!(found, Err(HubError::NoSuchAddress | HubError::AddressGone)) {
        network.unknown.count(client);
    }
    found.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_called() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.7",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::7f00:1",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "2001::1",
            "2002:7f00:1::1",
            "3fff::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "192.0.1.1",
            "198.17.0.1",
            "2606:4700::1111",
            "2a01:4f8::1",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn a_public_hub_has_a_dns_name_and_no_port() {
        assert_eq!(
            peer_url("hub.example.org", false).as_deref(),
            Some("https://hub.example.org")
        );
        for name in [
            "localhost",
            "intranet",
            "127.0.0.1",
            "8.8.8.8",
            "127.1",
            "hub.example.org:22",
            "169.254.169.254:80",
        ] {
            assert_eq!(peer_url(name, false), None, "{name}");
        }
        for (name, url) in [
            ("127.0.0.1:8743", "http://127.0.0.1:8743"),
            ("localhost:8743", "http://localhost:8743"),
            ("two.localhost:8443", "https://two.localhost:8443"),
            ("192.168.1.5:8443", "https://192.168.1.5:8443"),
        ] {
            assert_eq!(peer_url(name, true).as_deref(), Some(url));
        }
    }

    /// A denied domain takes the names below it along; a rule of the name itself wins.
    #[test]
    fn a_deny_covers_the_names_below() {
        let conn = super::super::store::open_in_memory();
        set_rule(&conn, "evil.example", Rule::Deny).unwrap();
        set_rule(&conn, "good.evil.example", Rule::Allow).unwrap();
        set_rule(&conn, "example.org", Rule::Allow).unwrap();
        for (name, rule) in [
            ("evil.example", Some(Rule::Deny)),
            ("a.b.evil.example", Some(Rule::Deny)),
            ("a.evil.example:8443", Some(Rule::Deny)),
            ("good.evil.example", Some(Rule::Allow)),
            ("notevil.example", None),
            ("hub.example.org", None),
        ] {
            assert_eq!(held(&conn, name).unwrap().rule, rule, "{name}");
        }
    }

    /// A call whose asker has gone keeps its turn until it ends.
    #[tokio::test]
    async fn a_dropped_call_keeps_its_turn() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let name = listener.local_addr().unwrap().to_string();
        let dir = tempfile::tempdir().unwrap();
        let mut config = HubConfig::default();
        config.network.private_peers = vec![name.clone()];
        let hub = super::super::Hub::with_config(dir.path(), config).unwrap();
        let state = HubState::new(hub);
        let call = state.call_peer(&name, "/api/info", None, By::Stranger(None));
        // The listener takes the connection and never answers.
        let timeout = tokio::time::timeout(Duration::from_millis(300), call);
        assert!(timeout.await.is_err());
        let strangers = &state.0.network.strangers;
        assert_eq!(strangers.available_permits(), STRANGERS_AT_ONCE - 1);
        assert_eq!(state.0.network.turns.available_permits(), CALLS_AT_ONCE);
        drop(listener);
        for _ in 0..100 {
            if strangers.available_permits() == STRANGERS_AT_ONCE {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the turn did not come back");
    }

    /// A public name that resolves to this computer is not called.
    #[test]
    fn the_resolver_leaves_out_private_addresses() {
        let network = Network::new(&HubConfig::default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = (network
            .public
            .get(format!("http://localhost:{port}/api/info")))
        .call()
        .unwrap_err();
        assert!(matches!(error, ureq::Error::HostNotFound), "{error}");
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err(), "nothing connected");
    }

    #[test]
    fn a_key_is_pinned_once_and_another_one_noted() {
        let mut conn = super::super::store::open_in_memory();
        let key = |byte| PeerKey {
            generation: 1,
            public: [byte; 32],
        };
        let (peer, pinned) = note_key(&mut conn, "one.example", &key(1), 10).unwrap();
        assert!(pinned && peer.public == Some([1; 32]) && peer.changed_at.is_none());
        let (peer, pinned) = note_key(&mut conn, "one.example", &key(1), 20).unwrap();
        assert!(!pinned && peer.checked_at == Some(20) && peer.changed_at.is_none());
        let (peer, pinned) = note_key(&mut conn, "one.example", &key(2), 30).unwrap();
        assert!(!pinned && peer.public == Some([1; 32]) && peer.changed_at == Some(30));
        assert_eq!(peer.seen, Some([2; 32]));
        // The old key again does not lift it: the operator does.
        let (peer, _) = note_key(&mut conn, "one.example", &key(1), 40).unwrap();
        assert_eq!(peer.changed_at, Some(30));
        assert!(forget_key(&conn, "one.example").unwrap());
        assert!(!forget_key(&conn, "one.example").unwrap());
        let (peer, pinned) = note_key(&mut conn, "one.example", &key(2), 50).unwrap();
        assert!(pinned && peer.public == Some([2; 32]) && peer.changed_at.is_none());
        assert_eq!(peer.seen, None);
        // A rule stays through all of it.
        assert!(set_rule(&conn, "one.example", Rule::Deny).unwrap());
        assert!(!set_rule(&conn, "one.example", Rule::Deny).unwrap());
        forget_key(&conn, "one.example").unwrap();
        assert_eq!(peers(&conn).unwrap()[0].rule, Some(Rule::Deny));
    }
}
