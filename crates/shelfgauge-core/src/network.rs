//! Names for the parties of another hub (V3 Phase 58).
//!
//! A hub makes up the public ids of its people and libraries itself, so an id that
//! came from another hub proves nothing: a hostile one can claim any. What is kept or
//! compared about a party of another hub is therefore its **network id**
//! ([`network_id`]), a hash of the hub's name and the id: no hub can claim the id of
//! another's. Calls carry the hub's name and the id itself, and each side works the
//! network id out.
//!
//! What is sealed between hubs is bound to both network ids and marked as such
//! ([`context`]): a hub that gives its own people ids shaped like network ids cannot
//! pass a record of theirs within the hub off as one between hubs.

use sha2::{Digest, Sha256};

/// The length of an id.
pub const ID_LEN: usize = 16;

const LABEL: &[u8] = b"shelfgauge network id v1\0";

/// Ends the context of a record between hubs; a record id holds no zero byte.
const BETWEEN: &[u8] = b"\0between hubs";

/// The network id of the party `id` of the hub `hub` (its name as
/// [`normalize_hub`](crate::address::normalize_hub) gives it): the first 16 bytes of
/// SHA-256 over a label, the name, a zero byte and the id.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::network::network_id;
///
/// let id = network_id("one.example", &[7; 16]);
/// assert_eq!(id, network_id("one.example", &[7; 16]));
/// assert_ne!(id, network_id("two.example", &[7; 16]));
/// ```
pub fn network_id(hub: &str, id: &[u8; ID_LEN]) -> [u8; ID_LEN] {
    let mut hash = Sha256::new();
    hash.update(LABEL);
    hash.update(hub.as_bytes());
    hash.update([0]);
    hash.update(id);
    let mut out = [0; ID_LEN];
    out.copy_from_slice(&hash.finalize()[..ID_LEN]);
    out
}

/// The context a record between hubs is sealed in: the network ids of both parties in
/// the order of the same record within a hub, the record's id (which must be a valid
/// one: it holds no zero byte), and the mark.
pub fn context(first: &[u8; ID_LEN], second: &[u8; ID_LEN], record_id: &str) -> Vec<u8> {
    [first, second, record_id.as_bytes(), BETWEEN].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Worked out with Python's hashlib.
    #[test]
    fn network_ids_match_the_vectors() {
        for (hub, id, want) in [
            (
                "hub.example.org",
                [7; 16],
                "9272574f723de5cb8bbad109eae377d1",
            ),
            (
                "127.0.0.1:8743",
                [0; 16],
                "91cf2720e124226c5c3ca7748284db37",
            ),
        ] {
            assert_eq!(hex(&network_id(hub, &id)), want, "{hub}");
        }
    }

    #[test]
    fn a_record_within_a_hub_never_has_the_context_of_one_between_hubs() {
        let (a, b) = ([1; 16], [2; 16]);
        let within = crate::mailbox::context(&a, &b, "record").unwrap();
        let between = context(&a, &b, "record");
        assert_ne!(within, between);
        assert!(between.starts_with(&within));
        // Nor can a record id stand for the mark.
        assert!(crate::mailbox::context(&a, &b, "record\0between hubs").is_err());
        assert!(crate::mail::context(&a, &b, "record\0between hubs").is_err());
    }
}
