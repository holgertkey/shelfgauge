//! The recovery code of a hub account: a random code the person keeps (on paper, in
//! a password manager) under which the hub keeps a sealed copy of the account's keys,
//! so a forgotten password and a lost phone cost no personal data (V3 Phase 43).
//!
//! - **The code** is [`CODE_CHARS`] characters of Crockford's base32 (130 random
//!   bits), shown in groups of four ([`RecoveryCode::grouped`]). Parsing ignores case,
//!   spaces and dashes and reads `O` as `0`, `I` and `L` as `1`.
//! - **Its keys:** HKDF-SHA256 (RFC 5869, no salt: the code is random and long enough
//!   that no stretching nor salt is needed) of the code's canonical ASCII gives the
//!   **recovery login** (info [`LOGIN_INFO`]; the hub keeps its SHA-256 and compares
//!   it, as it does a password's login key) and the **recovery wrapping key** (info
//!   [`WRAPPING_INFO`]), which seals the account's [`KeySlots`] as a record of kind
//!   [`RECOVERY_KIND`] (empty id). The hub sees only the login, which tells nothing
//!   about the wrapping key.
//!
//! The interop vectors are in `tests/fixtures/publication/recovery.json` of the
//! `shelfgauge` repository.

use std::fmt;

use crate::keys::{KEY_LEN, KeySlots, RecordError};
use crate::password::hmac_sha256;
use crate::publication::NONCE_LEN;

/// The characters of a recovery code.
pub const CODE_CHARS: usize = 26;

/// The random bytes a code is made from (the first 130 of their 136 bits are used).
pub const CODE_RANDOM_LEN: usize = 17;

/// The HKDF info of the recovery login.
pub const LOGIN_INFO: &[u8] = b"shelfgauge recovery login key";

/// The HKDF info of the recovery wrapping key.
pub const WRAPPING_INFO: &[u8] = b"shelfgauge recovery wrapping key";

/// The kind under which the key slots are sealed under the recovery wrapping key.
pub const RECOVERY_KIND: &str = "recovery";

/// Crockford's base32 alphabet.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The characters of one group in [`RecoveryCode::grouped`].
const GROUP: usize = 4;

/// Why a text is not a recovery code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    /// A character outside Crockford's base32 (and the ignored separators).
    #[error("a recovery code has only the letters and digits it was shown with")]
    BadCharacter,
    /// Too few or too many characters.
    #[error("a recovery code has {CODE_CHARS} letters and digits")]
    BadLength,
}

/// A recovery code in its canonical form (upper case, no separators). `Debug` hides
/// it.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryCode(String);

impl fmt::Debug for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryCode(..)")
    }
}

/// The two keys of a recovery code. `Debug` hides them.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryKeys {
    /// The key whose SHA-256 the hub compares on the recovery page.
    pub login_key: [u8; KEY_LEN],
    /// The key that seals the hub's copy of the account's key slots.
    pub wrapping_key: [u8; KEY_LEN],
}

impl fmt::Debug for RecoveryKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKeys(..)")
    }
}

impl RecoveryCode {
    /// The code of `random` (fresh random bytes from the caller: this crate takes no
    /// randomness).
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::recovery::RecoveryCode;
    ///
    /// let code = RecoveryCode::from_random([0xff; 17]);
    /// assert_eq!(code.as_str(), "ZZZZZZZZZZZZZZZZZZZZZZZZZZ");
    /// ```
    pub fn from_random(random: [u8; CODE_RANDOM_LEN]) -> Self {
        let bits = u128::from_be_bytes(random[..16].try_into().expect("16 bytes"));
        let low = random[16];
        let mut out = String::with_capacity(CODE_CHARS);
        for i in 0..CODE_CHARS {
            // 130 bits: the 128 of `bits`, then the top two of `low`.
            let shift = 5 * i;
            let value = if shift + 5 <= 128 {
                (bits >> (128 - 5 - shift)) & 0x1f
            } else {
                let high = (bits & 0x7) << 2;
                high | u128::from(low >> 6)
            };
            out.push(char::from(ALPHABET[value as usize]));
        }
        Self(out)
    }

    /// Reads a code as a person types it back: case, spaces and dashes do not matter,
    /// `O` is `0`, `I` and `L` are `1`.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::recovery::RecoveryCode;
    ///
    /// let code = RecoveryCode::parse("abcd-efgh-jkmn-pqrs-tvwx-yz01-oi").unwrap();
    /// assert_eq!(code.as_str(), "ABCDEFGHJKMNPQRSTVWXYZ0101");
    /// assert!(RecoveryCode::parse("abcd").is_err());
    /// ```
    pub fn parse(text: &str) -> Result<Self, CodeError> {
        let mut out = String::with_capacity(CODE_CHARS);
        for c in text.chars() {
            if c.is_whitespace() || c == '-' {
                continue;
            }
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                c => c,
            };
            if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) {
                return Err(CodeError::BadCharacter);
            }
            out.push(c);
        }
        if out.len() != CODE_CHARS {
            return Err(CodeError::BadLength);
        }
        Ok(Self(out))
    }

    /// The canonical form: [`CODE_CHARS`] upper-case characters, no separators.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The code as it is shown: groups of four joined by dashes.
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::recovery::RecoveryCode;
    ///
    /// let code = RecoveryCode::from_random([0; 17]);
    /// assert_eq!(code.grouped(), "0000-0000-0000-0000-0000-0000-00");
    /// ```
    pub fn grouped(&self) -> String {
        let chunks: Vec<&str> = (0..self.0.len())
            .step_by(GROUP)
            .map(|i| &self.0[i..(i + GROUP).min(self.0.len())])
            .collect();
        chunks.join("-")
    }

    /// The recovery login and wrapping key of this code.
    pub fn keys(&self) -> RecoveryKeys {
        let prk = hmac_sha256(&[0; 32], &[self.0.as_bytes()]);
        RecoveryKeys {
            login_key: hmac_sha256(&prk, &[LOGIN_INFO, &[1]]),
            wrapping_key: hmac_sha256(&prk, &[WRAPPING_INFO, &[1]]),
        }
    }
}

impl RecoveryKeys {
    /// `slots` sealed as the hub's copy under the wrapping key with `nonce`.
    pub fn seal(&self, slots: &KeySlots, nonce: [u8; NONCE_LEN]) -> Vec<u8> {
        slots.seal(&self.wrapping_key, RECOVERY_KIND, nonce)
    }

    /// Opens the hub's copy sealed by [`RecoveryKeys::seal`].
    pub fn open(&self, sealed: &[u8]) -> Result<KeySlots, RecordError> {
        KeySlots::open(&self.wrapping_key, RECOVERY_KIND, sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_holds_130_bits_in_order() {
        let mut random = [0u8; 17];
        // Bit 4 of the first byte is the lowest bit of the first character.
        random[0] = 0b0000_1000;
        assert_eq!(&RecoveryCode::from_random(random).as_str()[..2], "10");
        let mut last = [0u8; 17];
        last[15] = 0b0000_0111;
        last[16] = 0b1100_0000;
        let code = RecoveryCode::from_random(last);
        assert_eq!(&code.as_str()[25..], "Z");
        assert_eq!(&code.as_str()[..25], "0".repeat(25));
        // The low six bits of the last byte are not used.
        let mut unused = [0u8; 17];
        unused[16] = 0b0011_1111;
        assert_eq!(RecoveryCode::from_random(unused).as_str(), "0".repeat(26));
    }

    #[test]
    fn parsing_reads_back_what_was_shown_and_forgives_the_usual_slips() {
        let code = RecoveryCode::from_random([0xa5; 17]);
        assert_eq!(RecoveryCode::parse(&code.grouped()).unwrap(), code);
        let typed = code.grouped().to_lowercase().replace('-', " ");
        assert_eq!(RecoveryCode::parse(&format!("  {typed}\n")).unwrap(), code);
        let zeros = RecoveryCode::from_random([0; 17]);
        assert_eq!(RecoveryCode::parse(&"o".repeat(26)).unwrap(), zeros);
        assert_eq!(
            RecoveryCode::parse(&"il".repeat(13)).unwrap().as_str(),
            "1".repeat(26)
        );
        assert_eq!(
            RecoveryCode::parse(&"U".repeat(26)),
            Err(CodeError::BadCharacter)
        );
        assert_eq!(
            RecoveryCode::parse(&"É".repeat(26)),
            Err(CodeError::BadCharacter)
        );
        assert_eq!(
            RecoveryCode::parse(&"0".repeat(25)),
            Err(CodeError::BadLength)
        );
        assert_eq!(
            RecoveryCode::parse(&"0".repeat(27)),
            Err(CodeError::BadLength)
        );
    }

    #[test]
    fn the_keys_differ_and_belong_to_the_code() {
        let a = RecoveryCode::from_random([1; 17]).keys();
        let b = RecoveryCode::from_random([2; 17]).keys();
        assert_ne!(a.login_key, a.wrapping_key);
        assert_ne!(a.login_key, b.login_key);
        assert_eq!(format!("{a:?}"), "RecoveryKeys(..)");
        assert_eq!(
            format!("{:?}", RecoveryCode::from_random([1; 17])),
            "RecoveryCode(..)"
        );
    }

    #[test]
    fn the_copy_opens_only_with_its_code() {
        let mut slots = KeySlots::new([3; 32]);
        slots.add_personal(1, [4; 32]);
        let keys = RecoveryCode::from_random([7; 17]).keys();
        let sealed = keys.seal(&slots, [9; 12]);
        assert_eq!(keys.open(&sealed).unwrap(), slots);
        let other = RecoveryCode::from_random([8; 17]).keys();
        assert_eq!(other.open(&sealed), Err(RecordError::Decrypt));
        // Not a bundle: the kind is bound.
        assert!(KeySlots::open(&keys.wrapping_key, crate::keys::BUNDLE_KIND, &sealed).is_err());
    }
}
