//! The proof of work of a new library (V3 Phase 44, decision 1): a script pays for
//! each library it registers on a hub with open registration.
//!
//! The hub gives out a challenge (opaque bytes, signed by the hub) and a number of
//! bits; the answer is [`PUZZLES`] nonces, one per sub-puzzle `i`, each making
//! `SHA-256(challenge ‖ i ‖ nonce_i)` start with `bits` zero bits (`i` one byte,
//! `nonce_i` eight bytes little endian). Sixteen small puzzles take the same mean time
//! as one with four more bits, with far less spread: an unlucky person does not wait
//! several times the mean. The hub checks sixteen hashes, for nothing.
//!
//! SHA-256 and not a memory-hard function: the hub would pay for each check itself,
//! a flood vector of its own.

use sha2::{Digest, Sha256};

/// The number of sub-puzzles of an answer.
pub const PUZZLES: usize = 16;

/// The most bits a puzzle may ask for (a nonce is searched among `u64`, and a solver
/// refuses more as a hub's mistake).
pub const MAX_BITS: u8 = 32;

/// The hash of sub-puzzle `index` with `nonce`.
pub fn puzzle_hash(challenge: &[u8], index: u8, nonce: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(challenge);
    hasher.update([index]);
    hasher.update(nonce.to_le_bytes());
    hasher.finalize().into()
}

/// The number of leading zero bits of `hash`.
pub fn leading_zero_bits(hash: &[u8]) -> u32 {
    let mut bits = 0;
    for byte in hash {
        if *byte == 0 {
            bits += 8;
        } else {
            return bits + byte.leading_zeros();
        }
    }
    bits
}

/// Whether `nonce` solves sub-puzzle `index` of `challenge` at `bits`.
pub fn solves(challenge: &[u8], index: u8, nonce: u64, bits: u8) -> bool {
    leading_zero_bits(&puzzle_hash(challenge, index, nonce)) >= u32::from(bits)
}

/// Whether `nonces` answer `challenge` at `bits`: exactly [`PUZZLES`] of them, each
/// solving its sub-puzzle.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::pow;
///
/// let nonces = pow::solve(b"challenge", 4).unwrap();
/// assert!(pow::check(b"challenge", &nonces, 4));
/// assert!(!pow::check(b"another one", &nonces, 4));
/// assert!(!pow::check(b"challenge", &nonces[1..], 4));
/// ```
pub fn check(challenge: &[u8], nonces: &[u64], bits: u8) -> bool {
    nonces.len() == PUZZLES
        && (nonces.iter().enumerate()).all(|(i, nonce)| solves(challenge, i as u8, *nonce, bits))
}

/// The smallest nonce solving sub-puzzle `index` of `challenge` at `bits`; `None`
/// when `bits` is above [`MAX_BITS`].
pub fn solve_puzzle(challenge: &[u8], index: u8, bits: u8) -> Option<u64> {
    if bits > MAX_BITS {
        return None;
    }
    (0..=u64::MAX).find(|nonce| solves(challenge, index, *nonce, bits))
}

/// The answer to `challenge` at `bits`, the sub-puzzles one after another (the
/// library solves them on several threads); `None` when `bits` is above
/// [`MAX_BITS`].
pub fn solve(challenge: &[u8], bits: u8) -> Option<[u64; PUZZLES]> {
    let mut nonces = [0; PUZZLES];
    for (i, nonce) in nonces.iter_mut().enumerate() {
        *nonce = solve_puzzle(challenge, i as u8, bits)?;
    }
    Some(nonces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_zero_bits_are_counted() {
        assert_eq!(leading_zero_bits(&[0x80]), 0);
        assert_eq!(leading_zero_bits(&[0x01]), 7);
        assert_eq!(leading_zero_bits(&[0, 0x20]), 10);
        assert_eq!(leading_zero_bits(&[0, 0]), 16);
    }

    #[test]
    fn answers_are_checked_per_puzzle() {
        let challenge = b"a challenge";
        let nonces = solve(challenge, 6).unwrap();
        assert!(check(challenge, &nonces, 6));
        assert!(check(challenge, &nonces, 0));
        // The nonces belong to their own index.
        let mut swapped = nonces;
        swapped.swap(0, 1);
        assert!(nonces[0] == nonces[1] || !check(challenge, &swapped, 6));
        assert!(!check(challenge, &[], 0));
        assert_eq!(solve(challenge, MAX_BITS + 1), None);
    }
}
