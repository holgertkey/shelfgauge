//! The proof of work of a new library on the hub's side (V3 Phase 44, decision 1):
//! stateless challenges signed under the hub's secret, checked once.
//!
//! A challenge is `version (1) ‖ issued_at (8, big endian) ‖ bits (1) ‖ random (16) ‖
//! tag (16)`, the tag the first 16 bytes of HMAC-SHA256 over the rest under a key
//! derived from `hub_secret`. The hub keeps nothing until it is spent: then its
//! SHA-256 is kept until it expires, so one challenge makes one library. The answer
//! is checked by [`shelfgauge_core::pow::check`]. Challenges and nonces are not
//! logged.

use std::net::IpAddr;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::HubError;
use super::limits::IpRange;
use crate::storage::StorageError;

/// How long a challenge may be answered, in seconds.
pub const CHALLENGE_TTL: i64 = 300;

/// The version byte of a challenge.
const VERSION: u8 = 1;

/// The length of a challenge without its tag.
const BODY_LEN: usize = 1 + 8 + 1 + 16;

/// The length of a challenge's tag.
const TAG_LEN: usize = 16;

/// The length of a challenge.
pub const CHALLENGE_LEN: usize = BODY_LEN + TAG_LEN;

/// Seconds a challenge may come from the future (clock steps of the hub).
const SKEW: i64 = 60;

fn mac(hub_secret: &[u8]) -> Hmac<Sha256> {
    let mut derive =
        <Hmac<Sha256> as KeyInit>::new_from_slice(hub_secret).expect("HMAC takes any key length");
    derive.update(b"shelfgauge registration challenge\0");
    let key = derive.finalize().into_bytes();
    <Hmac<Sha256> as KeyInit>::new_from_slice(&key).expect("HMAC takes any key length")
}

/// A new challenge of `bits` at `now`, signed under `hub_secret`.
pub fn issue(hub_secret: &[u8], bits: u8, now: i64) -> Result<Vec<u8>, HubError> {
    let mut challenge = Vec::with_capacity(CHALLENGE_LEN);
    challenge.push(VERSION);
    challenge.extend_from_slice(&now.to_be_bytes());
    challenge.push(bits);
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| StorageError::Random(e.to_string()))?;
    challenge.extend_from_slice(&random);
    let mut mac = mac(hub_secret);
    mac.update(&challenge);
    challenge.extend_from_slice(&mac.finalize().into_bytes()[..TAG_LEN]);
    Ok(challenge)
}

/// Checks that `challenge` is the hub's, not expired at `now`, and that `nonces`
/// answer it; returns when it expires (until then a spent one is kept).
pub fn verify(
    hub_secret: &[u8],
    challenge: &[u8],
    nonces: &[u64],
    now: i64,
) -> Result<i64, HubError> {
    if challenge.len() != CHALLENGE_LEN || challenge[0] != VERSION {
        return Err(HubError::InvalidProof);
    }
    let (body, tag) = challenge.split_at(BODY_LEN);
    let mut mac = mac(hub_secret);
    mac.update(body);
    mac.verify_truncated_left(tag)
        .map_err(|_| HubError::InvalidProof)?;
    let issued = i64::from_be_bytes(body[1..9].try_into().expect("8 bytes"));
    let bits = body[9];
    if issued > now + SKEW || now - issued >= CHALLENGE_TTL {
        return Err(HubError::InvalidProof);
    }
    if !shelfgauge_core::pow::check(challenge, nonces, bits) {
        return Err(HubError::InvalidProof);
    }
    Ok(issued + CHALLENGE_TTL)
}

/// The network of a client address as kept during probation and matched against the
/// deny list: an IPv4 address's /24, an IPv6 address's /64 (never the address).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::registration::network;
///
/// assert_eq!(network("192.0.2.77".parse().unwrap()), "192.0.2.0/24");
/// assert_eq!(network("2001:db8::1".parse().unwrap()), "2001:db8::/64");
/// ```
pub fn network(ip: IpAddr) -> String {
    let ip = ip.to_canonical();
    let prefix = if ip.is_ipv4() { 24 } else { 64 };
    let range = IpRange::parse(&format!("{ip}/{prefix}")).expect("an address and its prefix");
    range.to_string()
}

/// A network of the deny list in its stored form (`192.0.2.0/24`), from an address or
/// a CIDR range; `None` if it is neither.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub::registration::deny_entry;
///
/// assert_eq!(deny_entry("192.0.2.9/24").as_deref(), Some("192.0.2.0/24"));
/// assert_eq!(deny_entry("2001:db8::1").as_deref(), Some("2001:db8::1/128"));
/// assert_eq!(deny_entry("example.org"), None);
/// ```
pub fn deny_entry(text: &str) -> Option<String> {
    IpRange::parse(text.trim()).map(|range| range.to_string())
}

/// Whether `ip` lies in one of the `denied` networks (stored forms).
pub fn is_denied(ip: IpAddr, denied: &[String]) -> bool {
    let ip = ip.to_canonical();
    (denied.iter())
        .filter_map(|entry| IpRange::parse(entry))
        .any(|range| range.contains(ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = &[7; 32];

    #[test]
    fn a_challenge_is_answered_once_in_time_and_only_with_its_bits() {
        let challenge = issue(SECRET, 4, 1000).unwrap();
        let nonces = shelfgauge_core::pow::solve(&challenge, 4).unwrap();
        assert_eq!(
            verify(SECRET, &challenge, &nonces, 1100).unwrap(),
            1000 + CHALLENGE_TTL
        );
        let late = verify(SECRET, &challenge, &nonces, 1000 + CHALLENGE_TTL);
        assert!(matches!(late, Err(HubError::InvalidProof)));
        let other_hub = verify(&[8; 32], &challenge, &nonces, 1100);
        assert!(matches!(other_hub, Err(HubError::InvalidProof)));
        // Fewer bits written into the challenge break its tag.
        let mut cheaper = challenge.clone();
        cheaper[9] = 0;
        let zeros = [0u64; shelfgauge_core::pow::PUZZLES];
        assert!(matches!(
            verify(SECRET, &cheaper, &zeros, 1100),
            Err(HubError::InvalidProof)
        ));
        assert!(matches!(
            verify(SECRET, &challenge[..20], &nonces, 1100),
            Err(HubError::InvalidProof)
        ));
    }

    #[test]
    fn networks_are_prefixes_and_deny_entries_ranges() {
        assert_eq!(network("::ffff:192.0.2.5".parse().unwrap()), "192.0.2.0/24");
        let denied = vec![
            deny_entry("192.0.2.0/24").unwrap(),
            deny_entry("2001:db8::/48").unwrap(),
        ];
        assert!(is_denied("192.0.2.200".parse().unwrap(), &denied));
        assert!(!is_denied("192.0.3.1".parse().unwrap(), &denied));
        assert!(is_denied("2001:db8:0:5::1".parse().unwrap(), &denied));
        assert!(!is_denied("2001:db9::1".parse().unwrap(), &denied));
    }
}
