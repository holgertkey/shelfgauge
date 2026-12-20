//! The log of privileged acts on this computer (V3 concept section 3.8, Phase 53.4):
//! making the library's recovery code, starting, cancelling and finishing a restore,
//! role changes, deleting profiles, and turning "this computer is my device" on and
//! off, with who did it and when (table `admin_log` of `userdata.sqlite` v26).
//!
//! `detail` names what the act was about (a profile's name, a role); it never holds a
//! code, a key or a password. Entries older than [`KEEP_DAYS`] go when a new one is
//! written. Shown on Dashboard → Admin log and by `shelfgauge profiles log`.

use rusqlite::{Connection, params};

use super::ProfileId;
use crate::storage::StorageError;

/// How long an entry is kept.
pub const KEEP_DAYS: i64 = 365;

/// How many entries the page shows.
pub const SHOWN: usize = 50;

/// How many of them the Dashboard shows.
pub const SHOWN_SHORT: usize = 5;

/// A privileged act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// The library's recovery code was made (or replaced).
    RecoveryCode,
    /// A restore of a library from its code was started here.
    RestoreStarted,
    /// A restore (here or of this library elsewhere) was cancelled.
    RestoreCancelled,
    /// This library was restored from its code.
    Restored,
    /// A profile's role changed.
    Role,
    /// A profile was deleted.
    ProfileDeleted,
    /// A person turned "this computer is my device" on.
    DeviceHereOn,
    /// A person turned it off (or the hub ended it).
    DeviceHereOff,
    /// A reader from another library, who had the catalog only, may ask for books too.
    BooksAllowed,
    /// Another library was trusted.
    TrustOn,
    /// What a trusted library's people get changed.
    TrustLevel,
    /// The trust in a library ended.
    TrustOff,
    /// The library gives its catalog to anyone who asks.
    AutomaticOn,
    /// It does not any more.
    AutomaticOff,
}

impl Act {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RecoveryCode => "recovery_code",
            Self::RestoreStarted => "restore_started",
            Self::RestoreCancelled => "restore_cancelled",
            Self::Restored => "restored",
            Self::Role => "role",
            Self::ProfileDeleted => "profile_deleted",
            Self::DeviceHereOn => "device_here_on",
            Self::DeviceHereOff => "device_here_off",
            Self::BooksAllowed => "books_allowed",
            Self::TrustOn => "trust_on",
            Self::TrustLevel => "trust_level",
            Self::TrustOff => "trust_off",
            Self::AutomaticOn => "automatic_on",
            Self::AutomaticOff => "automatic_off",
        }
    }

    /// The act as a sentence's verb phrase, for the page and the command.
    pub fn text(name: &str) -> &'static str {
        match name {
            "recovery_code" => "made the library's recovery code",
            "restore_started" => "started restoring a library from its code",
            "restore_cancelled" => "cancelled a restore of the library",
            "restored" => "restored the library from its code",
            "role" => "changed a role",
            "profile_deleted" => "deleted a profile",
            "device_here_on" => "made this computer their device",
            "device_here_off" => "stopped using this computer as their device",
            "books_allowed" => "allowed books to a reader from another library",
            "trust_on" => "trusted another library",
            "trust_level" => "changed what a trusted library gets",
            "trust_off" => "ended the trust in a library",
            "automatic_on" => "opened the catalog to anyone who asks",
            "automatic_off" => "stopped giving the catalog to anyone who asks",
            _ => "did something",
        }
    }
}

/// An entry of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// When (Unix seconds).
    pub at: i64,
    /// Who: the profile then, `None` for the command line (or a profile deleted since).
    pub profile: Option<ProfileId>,
    /// Their name now, if the profile still exists.
    pub name: Option<String>,
    /// The act's stored name ([`Act::as_str`]).
    pub act: String,
    /// What it was about.
    pub detail: String,
}

/// Writes an entry: `by` did `act` about `detail` at `now`; entries older than
/// [`KEEP_DAYS`] go.
///
/// # Examples
///
/// ```
/// use shelfgauge::annotations::store::UserData;
/// use shelfgauge::profiles::ProfileId;
/// use shelfgauge::profiles::admin_log::{self, Act};
///
/// let data = UserData::open_in_memory().unwrap();
/// let conn = data.lock();
/// admin_log::record(&conn, Some(ProfileId::FIRST), Act::Role, "Ann: reader", 100).unwrap();
/// let entries = admin_log::recent(&conn, 10).unwrap();
/// assert_eq!(entries[0].act, "role");
/// assert_eq!(entries[0].name.as_deref(), Some("Me"));
/// ```
pub fn record(
    conn: &Connection,
    by: Option<ProfileId>,
    act: Act,
    detail: &str,
    now: i64,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO admin_log (at, profile_id, act, detail) VALUES (?1, ?2, ?3, ?4)",
        params![now, by.map(|p| p.0), act.as_str(), detail],
    )?;
    conn.execute(
        "DELETE FROM admin_log WHERE at < ?1",
        [now - KEEP_DAYS * 86_400],
    )?;
    tracing::info!(
        act = act.as_str(),
        profile = by.map(|p| p.0),
        "privileged act"
    );
    Ok(())
}

/// The newest `limit` entries, newest first.
pub fn recent(conn: &Connection, limit: usize) -> Result<Vec<Entry>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT l.at, l.profile_id, p.name, l.act, l.detail
           FROM admin_log l LEFT JOIN profiles p ON p.id = l.profile_id
          ORDER BY l.at DESC, l.id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit as i64], |row| {
        Ok(Entry {
            at: row.get(0)?,
            profile: row.get::<_, Option<i64>>(1)?.map(ProfileId),
            name: row.get(2)?,
            act: row.get(3)?,
            detail: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::store::UserData;

    #[test]
    fn old_entries_go_and_the_newest_come_first() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        record(&conn, None, Act::RecoveryCode, "", 10).unwrap();
        record(&conn, Some(ProfileId(42)), Act::ProfileDeleted, "Bob", 20).unwrap();
        let entries = recent(&conn, 10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].act, "profile_deleted");
        // A profile deleted since: no name.
        assert_eq!(
            (entries[0].profile, entries[0].name.clone()),
            (Some(ProfileId(42)), None)
        );
        assert_eq!(entries[1].profile, None);
        record(&conn, None, Act::Restored, "", 10 + KEEP_DAYS * 86_400 + 1).unwrap();
        let entries = recent(&conn, 10).unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(recent(&conn, 1).unwrap().len(), 1);
    }
}
