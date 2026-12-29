//! The operator's tools (V3 Phase 41, concept 3.6): the append-only operator log, the
//! status row the serving hub writes for `shelfgauge hub status`, the hub's counts,
//! the refusals counted in memory, and each library's outward counters of the day
//! (Phase 56).
//!
//! Only metadata the hub already has, and in aggregate: counters per hub (and per
//! library in the database), never per person. Libraries and accounts appear by their
//! internal ids; a reason the operator writes is stored here and in the library's
//! notice, never in the journal (it may name a person).

use std::collections::BTreeMap;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::HubError;

/// The longest reason of an operator action, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// A status row older than this (seconds) means the hub is not serving.
pub const STATUS_STALE_SECS: i64 = 180;

/// How often the serving hub writes its status row (seconds).
pub const STATUS_INTERVAL_SECS: u64 = 60;

/// Unix seconds as `2026-11-24 07:10 UTC` (the operator's commands and warnings).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::operator::time_text;
///
/// assert_eq!(time_text(0), "1970-01-01 00:00 UTC");
/// assert_eq!(time_text(1_795_000_000), "2026-11-18 11:06 UTC");
/// ```
pub fn time_text(at: i64) -> String {
    let days = at.div_euclid(86_400);
    let secs = at.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        secs / 3600,
        secs % 3600 / 60
    )
}

/// Checks the reason of an operator action: one paragraph of at most
/// [`MAX_REASON_CHARS`] characters without control characters other than newlines.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::operator::check_reason;
///
/// assert_eq!(check_reason("  spam  ").unwrap(), "spam");
/// assert!(check_reason("a\u{7}b").is_err());
/// ```
pub fn check_reason(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.chars().count() > MAX_REASON_CHARS {
        return Err(format!(
            "the reason is longer than {MAX_REASON_CHARS} characters"
        ));
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err("the reason has control characters".to_owned());
    }
    Ok(text.to_owned())
}

/// One entry of the operator log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// The entry's number.
    pub id: i64,
    /// When (Unix seconds).
    pub at: i64,
    /// The command (`invite`, `takedown`, `quota`, `delete-library`, `suspend`, …).
    pub action: String,
    /// The library's internal id, if the action was on one.
    pub library: Option<i64>,
    /// The account's internal id, if the action was on one.
    pub account: Option<i64>,
    /// What changed (a quota's new value, a publication id), not personal.
    pub detail: String,
    /// The reason the operator gave.
    pub reason: String,
}

/// An action of the operator, to be logged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Action<'a> {
    /// The command.
    pub action: &'a str,
    /// The library's internal id.
    pub library: Option<i64>,
    /// The account's internal id.
    pub account: Option<i64>,
    /// What changed.
    pub detail: &'a str,
    /// The reason.
    pub reason: &'a str,
}

/// Appends `action` to the operator log at `now`.
pub fn log(conn: &Connection, action: &Action<'_>, now: i64) -> Result<(), HubError> {
    conn.execute(
        "INSERT INTO operator_log (at, action, library_id, account_id, detail, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            now,
            action.action,
            action.library,
            action.account,
            action.detail,
            action.reason
        ],
    )?;
    Ok(())
}

/// The newest `limit` entries of the operator log (of one library, if given), newest
/// first.
pub fn entries(
    conn: &Connection,
    library: Option<i64>,
    limit: u32,
) -> Result<Vec<LogEntry>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT id, at, action, library_id, account_id, detail, reason FROM operator_log
         WHERE ?1 IS NULL OR library_id = ?1 ORDER BY id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![library, limit], |r| {
        Ok(LogEntry {
            id: r.get(0)?,
            at: r.get(1)?,
            action: r.get(2)?,
            library: r.get(3)?,
            account: r.get(4)?,
            detail: r.get(5)?,
            reason: r.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What the operator did to a library or one of its accounts, as the library reads it
/// (`GET /api/library/notices`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// The notice's number (increasing).
    pub id: i64,
    /// When.
    pub at: i64,
    /// `takedown`, `quota`, `suspended`, `resumed`, `account_suspended`,
    /// `account_resumed`, `account_deleted`.
    pub kind: String,
    /// The account's public id, for an action on one account.
    pub account: Option<super::AccountId>,
    /// What changed (a publication id, the new quotas).
    pub detail: String,
    /// The operator's reason.
    pub reason: String,
}

/// The most notices kept per library: the oldest go first.
pub const MAX_NOTICES: i64 = 50;

/// Adds a notice for `library` (keeping the newest [`MAX_NOTICES`]).
pub fn add_notice(
    conn: &Connection,
    library: i64,
    kind: &str,
    account: Option<&super::AccountId>,
    detail: &str,
    reason: &str,
    now: i64,
) -> Result<(), HubError> {
    conn.execute(
        "INSERT INTO library_notices (library_id, created_at, kind, account, detail, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            library,
            now,
            kind,
            account.map(|a| a.as_bytes().to_vec()),
            detail,
            reason
        ],
    )?;
    conn.execute(
        "DELETE FROM library_notices WHERE library_id = ?1 AND id NOT IN
           (SELECT id FROM library_notices WHERE library_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![library, MAX_NOTICES],
    )?;
    Ok(())
}

/// The mark of the state of `library` that the operator changes: whether it is
/// suspended and the number of its newest notice (`GET /api/library/pending`, V3 Phase
/// 56.2). Not its usage, which changes all the time.
pub fn state_mark(conn: &Connection, library: i64) -> Result<String, HubError> {
    let newest: i64 = conn
        .prepare_cached("SELECT coalesce(max(id), 0) FROM library_notices WHERE library_id = ?1")?
        .query_row([library], |r| r.get(0))?;
    let suspended = u8::from(super::store::library_suspended(conn, library)?);
    Ok(format!("{suspended}-{newest}"))
}

/// The notices of `library`, oldest first.
pub fn notices(conn: &Connection, library: i64) -> Result<Vec<Notice>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, created_at, kind, account, detail, reason FROM library_notices
         WHERE library_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([library], |r| {
        Ok(Notice {
            id: r.get(0)?,
            at: r.get(1)?,
            kind: r.get(2)?,
            account: r
                .get::<_, Option<Vec<u8>>>(3)?
                .and_then(|b| <[u8; 16]>::try_from(b).ok())
                .map(super::AccountId::new),
            detail: r.get(4)?,
            reason: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The operator's message to everyone (`hub notice`) and when it was set.
pub fn hub_notice(conn: &Connection) -> Result<Option<(String, i64)>, HubError> {
    Ok(conn
        .query_row(
            "SELECT text, set_at FROM hub_notice WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Sets the operator's message to everyone, or clears it (`None`).
pub fn set_hub_notice(conn: &Connection, text: Option<&str>, now: i64) -> Result<(), HubError> {
    match text {
        Some(text) => conn.execute(
            "INSERT OR REPLACE INTO hub_notice (id, text, set_at) VALUES (1, ?1, ?2)",
            params![text, now],
        )?,
        None => conn.execute("DELETE FROM hub_notice", [])?,
    };
    Ok(())
}

/// The in-memory counters of a serving hub, as its status row holds them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    /// Calls held open now.
    pub held: u64,
    /// Calls answered at once over a cap of held calls, since the start.
    pub held_over_cap: u64,
    /// The UTC day (Unix seconds / 86 400) of `refused_today`.
    pub day: i64,
    /// Requests refused by a limit today, by error code (`rate_limited`,
    /// `quota_exceeded`, …).
    pub refused_today: BTreeMap<String, u64>,
    /// Requests refused by a limit in the last hour.
    pub refused_last_hour: u64,
    /// The soft open-files limit the hub raised at its start (Phase A); `None` where
    /// there is none (Windows) or before 0.28.
    pub open_files: Option<u64>,
    /// `[limits] max_held_calls` in force (an `auto` value found on the hub's
    /// machine); `None` before 0.28.
    pub max_held_calls: Option<u32>,
    /// `[limits] max_total_bytes` in force; `None` before 0.28.
    pub max_total_bytes: Option<u64>,
    /// The machine limits with their sources ([`super::config::HubConfig::machine_line`]).
    pub machine: Option<String>,
    /// The median wait for the database over the last minute, in milliseconds
    /// (Phase A, load shedding).
    pub wait_p50_ms: u64,
    /// The 95th percentile of that wait.
    pub wait_p95_ms: u64,
    /// Held calls answered at once and reads answered `busy` while shedding load, in
    /// the last hour.
    pub shed_last_hour: u64,
}

/// The status row of the serving hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusRow {
    /// When the hub started.
    pub started_at: i64,
    /// When it wrote this row.
    pub written_at: i64,
    /// Its program version.
    pub version: String,
    /// The SHA-256 of the `hub.toml` text it read last.
    pub config_hash: Vec<u8>,
    /// Its counters.
    pub counters: Counters,
}

/// Writes the status row.
pub fn write_status(conn: &Connection, row: &StatusRow) -> Result<(), HubError> {
    let counters =
        serde_json::to_string(&row.counters).map_err(|e| HubError::Io(std::io::Error::other(e)))?;
    conn.execute(
        "INSERT OR REPLACE INTO hub_status
           (id, started_at, written_at, version, config_hash, counters)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![
            row.started_at,
            row.written_at,
            row.version,
            row.config_hash,
            counters
        ],
    )?;
    Ok(())
}

/// The status row, if a hub ever served this database.
pub fn read_status(conn: &Connection) -> Result<Option<StatusRow>, HubError> {
    let row = conn
        .query_row(
            "SELECT started_at, written_at, version, config_hash, counters FROM hub_status
             WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    Ok(row.map(
        |(started_at, written_at, version, config_hash, counters)| StatusRow {
            started_at,
            written_at,
            version,
            config_hash,
            counters: serde_json::from_str(&counters).unwrap_or_default(),
        },
    ))
}

/// The hub's libraries and accounts, counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct HubCounts {
    /// Libraries.
    pub libraries: u64,
    /// Suspended libraries.
    pub suspended_libraries: u64,
    /// Libraries created in the last 24 hours (deleted ones included).
    pub new_libraries_day: u64,
    /// Libraries created in the last hour (deleted ones included).
    pub registrations_hour: u64,
    /// Libraries in probation.
    pub in_probation: u64,
    /// Established libraries.
    pub established: u64,
    /// Accounts, the libraries' own included.
    pub accounts: u64,
    /// Suspended accounts.
    pub suspended_accounts: u64,
    /// Devices.
    pub devices: u64,
    /// Publications.
    pub publications: u64,
    /// Bytes stored for all libraries.
    pub bytes: u64,
    /// Records with data in the libraries' mailboxes (V3 Phase 56).
    pub mailbox_records: u64,
    /// Their bytes.
    pub mailbox_bytes: u64,
    /// Read tokens: people granted access to another library's catalog.
    pub read_tokens: u64,
}

/// Counts the hub's libraries and accounts at `now` (probation of `probation_days`).
pub fn counts(conn: &Connection, now: i64, probation_days: u32) -> Result<HubCounts, HubError> {
    let sql = format!(
        "SELECT (SELECT count(*) FROM libraries),
                (SELECT count(*) FROM libraries WHERE state = 'suspended'),
                (SELECT count(*) FROM registrations WHERE at > ?1),
                (SELECT count(*) FROM accounts),
                (SELECT count(*) FROM accounts WHERE state = 'suspended'),
                (SELECT count(*) FROM devices),
                (SELECT count(*) FROM publications),
                (SELECT bytes FROM hub_bytes WHERE id = 1),
                (SELECT count(*) FROM registrations WHERE at > ?2),
                (SELECT count(*) FROM libraries l
                 WHERE {} > ?3),
                (SELECT count(*) FROM libraries WHERE established_at IS NOT NULL),
                (SELECT count(*) FROM mailbox WHERE data IS NOT NULL),
                (SELECT coalesce(sum(length(data)), 0) FROM mailbox),
                (SELECT count(*) FROM read_tokens)",
        super::store::probation_end_sql("?4")
    );
    Ok(conn.query_row(
        &sql,
        params![now - 86_400, now - 3600, now, probation_days],
        |r| {
            let n = |i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
            Ok(HubCounts {
                libraries: n(0)?,
                suspended_libraries: n(1)?,
                new_libraries_day: n(2)?,
                accounts: n(3)?,
                suspended_accounts: n(4)?,
                devices: n(5)?,
                publications: n(6)?,
                bytes: n(7)?,
                registrations_hour: n(8)?,
                in_probation: n(9)?,
                established: n(10)?,
                mailbox_records: n(11)?,
                mailbox_bytes: n(12)?,
                read_tokens: n(13)?,
            })
        },
    )?)
}

/// The error codes counted as refusals by a limit (a suspension is not a limit: its
/// refusals would make the watch script page the operator about their own action).
pub const REFUSAL_CODES: &[&str] = &[
    "rate_limited",
    "library_limit",
    "quota_exceeded",
    "hub_full",
    "too_large",
    "device_limit",
    "registration_paused",
    "invite_limit",
    "invalid_proof",
    "mailbox_full",
    "mail_limit",
    "book_limit",
];

/// A request refused by a limit, with its error code: set on the response by
/// [`HubError`]'s answer, counted by the hub's middleware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused(pub(crate) &'static str);

impl Refused {
    /// The refusal with the error code `code`, if it is one by a limit
    /// ([`REFUSAL_CODES`]).
    pub(crate) fn by_limit(code: &str) -> Option<Self> {
        (REFUSAL_CODES.iter())
            .find(|c| **c == code)
            .map(|c| Self(c))
    }
}

/// Who of a library made a refused request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusedBy {
    /// The library itself: its token, a reply token given to it, a read of its
    /// audience catalog.
    Library,
    /// A device of one of its accounts (shown to the operator only).
    Member,
}

/// The library a refused request came from (its token's or its device's, a reply
/// token's lending library, a read token's library), and who of it: set on the
/// response beside [`Refused`] when the hub knows it, so the refusal is counted for
/// that library too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefusedFor(pub(crate) i64, pub(crate) RefusedBy);

/// `response` with [`RefusedFor`] `library` and `by` when it is a refusal by a limit.
pub(crate) fn refused_for(
    mut response: axum::response::Response,
    library: i64,
    by: RefusedBy,
) -> axum::response::Response {
    if response.extensions().get::<Refused>().is_some() {
        response.extensions_mut().insert(RefusedFor(library, by));
    }
    response
}

/// Refusals counted in memory (gone at a restart): per code for the UTC day, and in
/// total per minute for the last hour.
#[derive(Debug, Default)]
pub(crate) struct Refusals {
    inner: Mutex<RefusalsInner>,
}

#[derive(Debug)]
struct RefusalsInner {
    day: i64,
    today: BTreeMap<&'static str, u64>,
    /// `(minute, count)` per slot `minute % 60`.
    minutes: [(i64, u64); 60],
}

impl Default for RefusalsInner {
    fn default() -> Self {
        Self {
            day: 0,
            today: BTreeMap::new(),
            minutes: [(i64::MIN, 0); 60],
        }
    }
}

impl Refusals {
    /// Counts a refusal with `code` at `now` (Unix seconds).
    pub(crate) fn count(&self, code: &'static str, now: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let day = now.div_euclid(86_400);
        if inner.day != day {
            inner.day = day;
            inner.today.clear();
        }
        *inner.today.entry(code).or_insert(0) += 1;
        let minute = now.div_euclid(60);
        let slot = &mut inner.minutes[minute.rem_euclid(60) as usize];
        if slot.0 != minute {
            *slot = (minute, 0);
        }
        slot.1 += 1;
    }

    /// The counters at `now`: today's per code, and the total of the last hour.
    pub(crate) fn snapshot(&self, now: i64) -> (i64, BTreeMap<String, u64>, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let day = now.div_euclid(86_400);
        let today = if inner.day == day {
            (inner.today.iter())
                .map(|(k, v)| ((*k).to_owned(), *v))
                .collect()
        } else {
            BTreeMap::new()
        };
        let minute = now.div_euclid(60);
        let hour = (inner.minutes.iter())
            .filter(|(m, _)| *m <= minute && minute.saturating_sub(*m) < 60)
            .map(|(_, n)| n)
            .sum();
        (day, today, hour)
    }
}

/// One library's outward counters of a UTC day (V3 Phase 56): what it sent to and got
/// from other libraries, and the requests refused by a limit that the hub could tell
/// came from it. Counts only, never who wrote to whom.
///
/// What its people did (`requests_sent`, `letters_sent`, `members_refused`) is the
/// operator's only: the library's admin gets [`LibraryDay::library_own`], so a library
/// learns nothing of its people's requests and letters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryDay {
    /// Access requests its accounts wrote into other libraries' mailboxes.
    pub requests_sent: u64,
    /// Records written into its own mailbox.
    pub mailbox_received: u64,
    /// Records it wrote with reply tokens (answers, grants).
    pub replies: u64,
    /// Reads of its audience catalog.
    pub audience_reads: u64,
    /// Copies it shared with other libraries' people (V3 Phase 52).
    pub copies_shared: u64,
    /// Reads of its shared copies (a book's parts and images).
    pub shared_reads: u64,
    /// Letters its accounts wrote (V3 Phase 53).
    pub letters_sent: u64,
    /// Replies it wrote to letters in its mailbox (V3 Phase 53).
    pub letters_replied: u64,
    /// Automatic letters it wrote (V3 Phase 55).
    pub letters_automatic: u64,
    /// Refused by a limit, by error code: requests of the library itself (its token,
    /// the reply tokens given to it, reads of its audience catalog).
    pub refused: BTreeMap<String, u64>,
    /// Refused by a limit, by error code: requests of its accounts' devices.
    pub members_refused: BTreeMap<String, u64>,
}

impl LibraryDay {
    /// Whether nothing was counted.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The refusals counted, the library's and its people's, all codes together.
    pub fn refused_total(&self) -> u64 {
        self.refused
            .values()
            .chain(self.members_refused.values())
            .sum()
    }

    /// The refusals counted, the library's and its people's, by code.
    pub fn all_refused(&self) -> BTreeMap<String, u64> {
        let mut all = self.refused.clone();
        for (code, n) in &self.members_refused {
            *all.entry(code.clone()).or_insert(0) += n;
        }
        all
    }

    /// What the library's admin may see: the counts of the library itself, without
    /// what its people did (`requests_sent`, `letters_sent`, `members_refused` left
    /// empty).
    pub fn library_own(&self) -> Self {
        Self {
            requests_sent: 0,
            letters_sent: 0,
            members_refused: BTreeMap::new(),
            ..self.clone()
        }
    }

    /// Adds `other`'s counts to these (the hub's sums).
    pub fn add(&mut self, other: &Self) {
        self.requests_sent += other.requests_sent;
        self.mailbox_received += other.mailbox_received;
        self.replies += other.replies;
        self.audience_reads += other.audience_reads;
        self.copies_shared += other.copies_shared;
        self.shared_reads += other.shared_reads;
        self.letters_sent += other.letters_sent;
        self.letters_replied += other.letters_replied;
        self.letters_automatic += other.letters_automatic;
        for (code, n) in &other.refused {
            *self.refused.entry(code.clone()).or_insert(0) += n;
        }
        for (code, n) in &other.members_refused {
            *self.members_refused.entry(code.clone()).or_insert(0) += n;
        }
    }
}

/// What a library did outward, for [`Outward::count`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutwardEvent {
    /// One of its accounts wrote an access request into another library's mailbox.
    RequestSent,
    /// A record was written into its mailbox.
    MailboxReceived,
    /// It wrote a record with a reply token.
    Reply,
    /// Its audience catalog was read.
    AudienceRead,
    /// It began a copy shared with other libraries' people.
    CopyShared,
    /// A blob of one of its shared copies was read.
    SharedRead,
    /// One of its accounts wrote a letter.
    LetterSent,
    /// It replied to a letter in its mailbox.
    LetterReplied,
    /// It wrote an automatic letter.
    LetterAutomatic,
}

/// The libraries' outward counters of the current UTC day, in memory; the serving hub
/// writes them to `library_days` with its status row ([`write_library_days`]) and
/// reads them back at its start ([`library_days`]), so a restart loses at most a
/// minute.
#[derive(Debug, Default)]
pub(crate) struct Outward {
    inner: Mutex<(i64, BTreeMap<i64, LibraryDay>)>,
}

impl Outward {
    /// The counters of `library` for the day of `now`, a new day starting empty.
    fn with<R>(&self, library: i64, now: i64, f: impl FnOnce(&mut LibraryDay) -> R) -> R {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let day = now.div_euclid(86_400);
        if inner.0 != day {
            *inner = (day, BTreeMap::new());
        }
        f(inner.1.entry(library).or_default())
    }

    /// Counts `event` of `library` at `now`.
    pub(crate) fn count(&self, library: i64, event: OutwardEvent, now: i64) {
        self.with(library, now, |d| match event {
            OutwardEvent::RequestSent => d.requests_sent += 1,
            OutwardEvent::MailboxReceived => d.mailbox_received += 1,
            OutwardEvent::Reply => d.replies += 1,
            OutwardEvent::AudienceRead => d.audience_reads += 1,
            OutwardEvent::CopyShared => d.copies_shared += 1,
            OutwardEvent::SharedRead => d.shared_reads += 1,
            OutwardEvent::LetterSent => d.letters_sent += 1,
            OutwardEvent::LetterReplied => d.letters_replied += 1,
            OutwardEvent::LetterAutomatic => d.letters_automatic += 1,
        });
    }

    /// Counts a request of `library` refused by a limit with `code` at `now` (`by`:
    /// the library itself or one of its people's devices).
    pub(crate) fn refused(&self, library: i64, by: RefusedBy, code: &str, now: i64) {
        self.with(library, now, |d| {
            let counts = match by {
                RefusedBy::Library => &mut d.refused,
                RefusedBy::Member => &mut d.members_refused,
            };
            *counts.entry(code.to_owned()).or_insert(0) += 1;
        });
    }

    /// Starts from `days` of `day` (read back at the start).
    pub(crate) fn seed(&self, day: i64, days: BTreeMap<i64, LibraryDay>) {
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = (day, days);
    }

    /// The day of `now` and its counters (empty when the day changed).
    pub(crate) fn snapshot(&self, now: i64) -> (i64, BTreeMap<i64, LibraryDay>) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let day = now.div_euclid(86_400);
        if inner.0 == day {
            (day, inner.1.clone())
        } else {
            (day, BTreeMap::new())
        }
    }
}

/// Replaces `library_days` with the counters of `day` (libraries with nothing
/// counted are left out; rows of an earlier day go).
pub fn write_library_days(
    conn: &mut Connection,
    day: i64,
    days: &BTreeMap<i64, LibraryDay>,
) -> Result<(), HubError> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM library_days", [])?;
    {
        // A library deleted since it was counted has no row to refer to.
        let mut insert = tx.prepare(
            "INSERT INTO library_days (library_id, day, counters)
             SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM libraries WHERE id = ?1)",
        )?;
        for (library, counters) in days.iter().filter(|(_, d)| !d.is_empty()) {
            let json = serde_json::to_string(counters)
                .map_err(|e| HubError::Io(std::io::Error::other(e)))?;
            insert.execute(params![library, day, json])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// The counters of `day` in `library_days`, by library (`only`: of one library).
pub fn library_days(
    conn: &Connection,
    day: i64,
    only: Option<i64>,
) -> Result<BTreeMap<i64, LibraryDay>, HubError> {
    let mut stmt = conn.prepare_cached(
        "SELECT library_id, counters FROM library_days
         WHERE day = ?1 AND (?2 IS NULL OR library_id = ?2)",
    )?;
    let rows = stmt.query_map(params![day, only], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut days = BTreeMap::new();
    for row in rows {
        let (library, json) = row?;
        days.insert(library, serde_json::from_str(&json).unwrap_or_default());
    }
    Ok(days)
}

/// The counters of `library` for the day of `now` (empty when nothing was counted).
pub fn library_day(conn: &Connection, library: i64, now: i64) -> Result<LibraryDay, HubError> {
    Ok(library_days(conn, now.div_euclid(86_400), Some(library))?
        .remove(&library)
        .unwrap_or_default())
}

/// One library's mailbox now: the records holding data (not the tombstones) and their
/// bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MailboxUse {
    /// Records with data.
    pub records: u64,
    /// Their bytes.
    pub bytes: u64,
}

/// The mailboxes holding data now, by library.
pub fn mailboxes(conn: &Connection) -> Result<BTreeMap<i64, MailboxUse>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT library_id, count(*), coalesce(sum(length(data)), 0) FROM mailbox
         WHERE data IS NOT NULL GROUP BY library_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            MailboxUse {
                records: r.get::<_, i64>(1)?.max(0) as u64,
                bytes: r.get::<_, i64>(2)?.max(0) as u64,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The read tokens (people granted access to its catalog) of `library`.
pub fn read_token_count(conn: &Connection, library: i64) -> Result<u64, HubError> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM read_tokens WHERE library_id = ?1",
        [library],
        |r| r.get(0),
    )?;
    Ok(n.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_append_only() {
        let conn = super::super::store::open_in_memory();
        let action = Action {
            action: "quota",
            library: Some(3),
            detail: "max_bytes=1024",
            reason: "asked by the admin",
            ..Action::default()
        };
        log(&conn, &action, 10).unwrap();
        log(
            &conn,
            &Action {
                action: "invite",
                ..Action::default()
            },
            20,
        )
        .unwrap();
        let all = entries(&conn, None, 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].action, "invite", "newest first");
        let own = entries(&conn, Some(3), 10).unwrap();
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].reason, "asked by the admin");
        assert!(conn.execute("DELETE FROM operator_log", []).is_err());
        assert!(
            conn.execute("UPDATE operator_log SET reason = ''", [])
                .is_err()
        );
        assert_eq!(entries(&conn, None, 10).unwrap().len(), 2);
    }

    #[test]
    fn the_status_row_round_trips() {
        let conn = super::super::store::open_in_memory();
        assert_eq!(read_status(&conn).unwrap(), None);
        let mut row = StatusRow {
            started_at: 1,
            written_at: 2,
            version: "0.26.0".into(),
            config_hash: vec![7; 32],
            counters: Counters::default(),
        };
        row.counters.refused_today.insert("rate_limited".into(), 3);
        write_status(&conn, &row).unwrap();
        row.written_at = 62;
        write_status(&conn, &row).unwrap();
        assert_eq!(read_status(&conn).unwrap(), Some(row));
    }

    #[test]
    fn refusals_are_counted_per_day_and_hour() {
        let refusals = Refusals::default();
        let t = 86_400 * 100 + 3600;
        refusals.count("rate_limited", t);
        refusals.count("rate_limited", t + 30);
        refusals.count("hub_full", t + 1800);
        let (_, today, hour) = refusals.snapshot(t + 1800);
        assert_eq!(today["rate_limited"], 2);
        assert_eq!(hour, 3);
        let (_, _, hour) = refusals.snapshot(t + 3600 + 61);
        assert_eq!(hour, 1, "the first two are over an hour old");
        let (_, today, hour) = refusals.snapshot(t + 86_400);
        assert!(today.is_empty(), "a new day");
        assert_eq!(hour, 0);
    }

    #[test]
    fn reasons_are_checked() {
        assert!(check_reason(&"x".repeat(MAX_REASON_CHARS + 1)).is_err());
        assert_eq!(check_reason("one\ntwo").unwrap(), "one\ntwo");
    }
}
