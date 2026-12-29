//! People and libraries of other hubs, as this library keeps them (V3 Phase 58.1).
//!
//! A hub makes up its ids, so another one could claim the id of a library trusted here.
//! What this library keeps by an id (requests, grants, blocks, trust, who was turned
//! away) is therefore keyed by the **network id** of a party of another hub ([`key`]);
//! beside it stand the hub's name and the id there, for the calls that name the person.
//! What is sealed between hubs is bound to both network ids ([`bound`]).
//!
//! **Waits** (`hub_waits`): a hub that does not answer holds up its own people only, and
//! this library asks it again after a while that grows ([`failed`], at most
//! [`MAX_WAIT`]), not at every round: each try costs the time of a call and one of the
//! day's writes with a reply token. A failure about one person holds up that person.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use shelfgauge_core::access::Ends;
use shelfgauge_core::network::network_id;

use super::ClientError;
use super::store::HubLibrary;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The first wait after a failure, in seconds; each next one is twice as long.
const FIRST_WAIT: i64 = 60;

/// The longest wait, in seconds.
pub const MAX_WAIT: i64 = 6 * 3600;

/// The id this library keeps `id` of the hub `hub` by: `id` itself for one of the
/// library's own hub (`None`), else its network id.
pub fn key(hub: Option<&str>, id: &AccountId) -> AccountId {
    match hub {
        None => *id,
        Some(hub) => AccountId::new(network_id(hub, id.as_bytes())),
    }
}

/// The address `address` that the hub `hub` gave, as this library keeps it: with the hub,
/// when it is another one.
pub fn address(hub: Option<&str>, address: &str) -> String {
    match hub {
        Some(hub) => format!("{address}@{hub}"),
        None => address.to_owned(),
    }
}

/// What a record between `library` and a person is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    library: AccountId,
    person: AccountId,
    between_hubs: bool,
}

impl Bound {
    /// The record's ends, as the formats of the core take them.
    pub fn ends(&self) -> Ends<'_> {
        Ends {
            library: self.library.as_bytes(),
            requester: self.person.as_bytes(),
            between_hubs: self.between_hubs,
        }
    }
}

/// What a record between `library` and the person kept as `person` ([`key`]) of the hub
/// `hub` is bound to. The library's hub is named as in its card: a library whose card
/// names another host is not found from other hubs.
pub fn bound(library: &HubLibrary, person: &AccountId, hub: Option<&str>) -> Bound {
    let own = library.hub_url.address_host();
    Bound {
        library: key(hub.map(|_| own), &library.library_id),
        person: *person,
        between_hubs: hub.is_some(),
    }
}

/// The person's hub when it is another one, and their id there, from the columns `hub` (at
/// `at`) and `hub_account` (the next one) of a row.
pub(super) fn of_row(r: &Row<'_>, at: usize) -> rusqlite::Result<Option<(String, AccountId)>> {
    let (hub, id): (Option<String>, Option<String>) = (r.get(at)?, r.get(at + 1)?);
    let wrong = || rusqlite::Error::InvalidColumnType(at + 1, "hub account".into(), Type::Text);
    hub.map(|hub| {
        let id = id.and_then(|id| id.parse().ok()).ok_or_else(wrong)?;
        Ok((hub, id))
    })
    .transpose()
}

/// Whether calls about the person `account` of the hub `hub` wait at `now`.
pub fn waits(
    conn: &Connection,
    hub: Option<&str>,
    account: &str,
    now: i64,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM hub_waits WHERE who IN (?1, ?2) AND until > ?3)",
        params![hub, account, now],
        |r| r.get(0),
    )?)
}

/// Whether a write with the reply token of a person of `hub` that failed with `error`
/// holds up this person only: [`ClientError::is_other_hub`], or the day's writes with the
/// token are used up, which the failures of another hub do.
pub fn holds_up(hub: Option<&str>, error: &ClientError) -> bool {
    error.is_other_hub() || hub.is_some() && error.code() == Some("rate_limited")
}

/// Whether `error` says that nothing goes to the person's whole hub now, not only to them.
pub fn is_whole_hub(error: &ClientError) -> bool {
    error.is_other_hub() && !matches!(error.code(), Some("peer_refused" | "rate_limited"))
}

/// Notes that a call about `account` of `hub` failed with `error`, one of [`holds_up`]:
/// their whole hub waits when it is silent or exchanges nothing with ours, else only the
/// person.
pub fn failed(
    conn: &Connection,
    hub: Option<&str>,
    account: &str,
    error: &ClientError,
    now: i64,
) -> Result<(), StorageError> {
    let who = match hub {
        Some(hub) if is_whole_hub(error) => hub,
        _ => account,
    };
    let tries: Option<u32> = conn
        .query_row("SELECT tries FROM hub_waits WHERE who = ?1", [who], |r| {
            r.get(0)
        })
        .optional()?;
    let tries = tries.unwrap_or(0);
    let wait = (FIRST_WAIT << tries.min(16)).min(MAX_WAIT);
    conn.execute(
        "INSERT OR REPLACE INTO hub_waits (who, tries, until) VALUES (?1, ?2, ?3)",
        params![who, tries.saturating_add(1), now + wait],
    )?;
    Ok(())
}

/// Notes that the hub `hub` is there: a record of its people came.
pub fn heard(conn: &Connection, hub: &str) -> Result<(), StorageError> {
    conn.execute("DELETE FROM hub_waits WHERE who = ?1", [hub])?;
    Ok(())
}

/// Notes that a call about `account` of `hub` came through.
pub fn came_through(
    conn: &Connection,
    hub: Option<&str>,
    account: &str,
) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM hub_waits WHERE who IN (?1, ?2)",
        params![hub, account],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::store::UserData;

    fn error(code: &str) -> ClientError {
        ClientError::Hub {
            retry_after: None,
            status: 424,
            code: code.into(),
            message: String::new(),
        }
    }

    #[test]
    fn a_silent_hub_waits_longer_each_time_and_one_person_alone() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let hub = Some("b.example");
        let silent = error("peer_unreachable");
        let mut at = 1000;
        for wait in [60, 120, 240] {
            failed(&conn, hub, "eve", &silent, at).unwrap();
            assert!(waits(&conn, hub, "eve", at + wait - 1).unwrap());
            assert!(waits(&conn, hub, "bob", at).unwrap(), "the whole hub");
            assert!(!waits(&conn, Some("c.example"), "eve", at).unwrap());
            assert!(!waits(&conn, None, "olga", at).unwrap());
            at += wait;
            assert!(!waits(&conn, hub, "eve", at).unwrap());
        }
        for _ in 0..100 {
            failed(&conn, hub, "eve", &silent, at).unwrap();
        }
        assert!(!waits(&conn, hub, "eve", at + MAX_WAIT).unwrap());
        came_through(&conn, hub, "bob").unwrap();
        assert!(!waits(&conn, hub, "eve", at).unwrap());

        for own in ["peer_refused", "rate_limited"] {
            assert!(holds_up(hub, &error(own)));
            failed(&conn, hub, "eve", &error(own), at).unwrap();
            assert!(waits(&conn, hub, "eve", at).unwrap());
            assert!(!waits(&conn, hub, "bob", at).unwrap());
            // Another person's success does not end it.
            came_through(&conn, hub, "bob").unwrap();
            assert!(waits(&conn, hub, "eve", at).unwrap());
            came_through(&conn, hub, "eve").unwrap();
        }
    }

    #[test]
    fn an_id_claimed_by_another_hub_is_another_id() {
        let id = AccountId::new([7; 16]);
        assert_eq!(key(None, &id), id);
        assert_ne!(key(Some("b.example"), &id), id);
        assert_ne!(key(Some("b.example"), &id), key(Some("c.example"), &id));
    }
}
