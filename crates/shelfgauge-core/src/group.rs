//! Group conversations on one hub (V3 Phase 53.1, concept section 3.3, decision 20):
//! a group is letters to several people, not an object on the hub. Every member gets a
//! sealed copy of their own ([`crate::mail`]); the group's id, the version of its list
//! and, in some letters, a mark travel inside the letter as its [`Group`] field.
//!
//! - **The list** ([`List`]) is the starter's alone: its name, the starter and the
//!   members with their public ids, addresses and public mail keys. Each change is a
//!   new version in a letter from the starter; a device takes the highest version, and
//!   only from the starter ([`crate::mail::open`] refuses a list from anyone else).
//!   The addresses are `name.library` without the hub, since a group is on one hub
//!   (S21); a later build may add fields, which are kept.
//! - **The marks** ([`INVITE`], [`JOINED`], [`DECLINED`], [`LIST`], [`LEFT`],
//!   [`REMOVED`]) say what a letter does besides its text. An invite carries the
//!   group's secret and the list; a list and a removal carry the list. A mark this
//!   build does not know is kept and shown as a plain message.
//! - **The pass** ([`pass`]) is `HMAC-SHA256(key = the group's secret, "shelfgauge
//!   group pass v1" ‖ 0 ‖ the member's public id)`: every member works it out for
//!   every other, and the hub keeps only the [`pass_hash`] of its text ([`pass_text`]),
//!   different for each member and with no group id.
//!
//! As everywhere in this crate the caller supplies the randomness (the group id, the
//! secret). Never logged: the secret, a pass, the name, the list.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::address::{account_key, parse_sign_in};
use crate::crypto::PUBLIC_KEY_LEN;
use crate::mail::{MailError, valid_letter_id};
use crate::mailbox::ID_LEN;

/// The most members of a group, the starter included: a bound of the format; the
/// hub's `[mail] group_members` (2 to this) is the limit that counts. As many as a
/// library may have accounts, so a whole library fits into one group (V3 Phase 56.12);
/// more would need another format, as every member gets a sealed copy with the list.
pub const MAX_MEMBERS: usize = 64;

/// The longest name of a group, in characters (the first line of the letter that
/// started it).
pub const MAX_NAME_CHARS: usize = 80;

/// The most bytes of what a letter that carries the list says besides it (its text,
/// quote and attachments together, in UTF-8 and compact JSON): with a list of 20
/// members it still fits the hub's default letter size (16 384 sealed); a hub that
/// allows more members needs larger letters ([`crate::mail::largest_invite_len`]).
pub const MAX_LIST_TEXT_BYTES: usize = 8000;

/// The length of a group's secret, in bytes.
pub const SECRET_LEN: usize = 32;

/// The length of a pass, in bytes.
pub const PASS_LEN: usize = 32;

/// The longest mark, in characters (a later build's marks included).
const MAX_MARK_CHARS: usize = 32;

/// The label of a pass.
const PASS_LABEL: &[u8] = b"shelfgauge group pass v1";

/// A mark: the starter invites the recipient; the letter carries the secret and the
/// list.
pub const INVITE: &str = "invite";
/// A mark: the writer joined (after **Join**), to the others.
pub const JOINED: &str = "joined";
/// A mark: the writer declined an invite, to the starter.
pub const DECLINED: &str = "declined";
/// A mark: the starter's current list (a rename, a new member, or the list to a member
/// who showed an older version); the letter carries the list.
pub const LIST: &str = "list";
/// A mark: the writer left the group, to the others.
pub const LEFT: &str = "left";
/// A mark: the starter took someone off the list; the letter carries the new list.
pub const REMOVED: &str = "removed";

/// The marks this build knows.
pub const MARKS: &[&str] = &[INVITE, JOINED, DECLINED, LIST, LEFT, REMOVED];

/// A member's public mail key, as the starter holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberKey {
    /// The key's generation (the member's personal key generation).
    pub generation: u32,
    /// The public key, base64url without padding (32 bytes).
    pub public: String,
}

/// A member of a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// The account's public id, 32 lower-case hex digits.
    pub account: String,
    /// The address on the group's hub, `name.library`.
    pub address: String,
    /// The public mail key.
    pub mail: MemberKey,
    /// Fields of a later build, kept.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// A group's list: the starter's alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct List {
    /// The group's name (at most [`MAX_NAME_CHARS`]).
    pub name: String,
    /// The starter's public id (32 lower-case hex digits), one of the members.
    pub starter: String,
    /// The members, the starter included (2 to [`MAX_MEMBERS`]); each account and
    /// address once.
    pub members: Vec<Member>,
    /// Fields of a later build, kept.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The group a letter belongs to: [`crate::mail::Letter::group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    /// The group's id, made by the starter's device (a valid letter id).
    pub id: String,
    /// The version of the list the letter is written under (from 1); a letter that
    /// carries the list carries this version of it.
    pub version: u32,
    /// What the letter does besides its text (one of [`MARKS`], or a later build's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// The group's secret, base64url ([`SECRET_LEN`] bytes): only in an invite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// The list: in an invite, a list and a removal, and only from the starter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<List>,
    /// Fields of a later build, kept.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Whether `text` is an account's public id as the hub writes it: 32 lower-case hex
/// digits.
pub fn valid_account(text: &str) -> bool {
    text.len() == 2 * ID_LEN && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The lower-case hex of a public id.
pub fn account_hex(id: &[u8; ID_LEN]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_exact<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    <[u8; N]>::try_from(bytes).ok()
}

impl MemberKey {
    /// The public key's bytes, or `None` if it is not 32 bytes of base64url.
    pub fn public_bytes(&self) -> Option<[u8; PUBLIC_KEY_LEN]> {
        decode_exact(&self.public)
    }
}

impl List {
    /// Checks the bounds: a name within [`MAX_NAME_CHARS`] and not blank, 2 to
    /// [`MAX_MEMBERS`] members with valid and distinct accounts and addresses
    /// (`name.library`, normalized), keys of 32 bytes and generations from 1, and the
    /// starter among them.
    pub fn check(&self) -> Result<(), MailError> {
        if self.name.trim().is_empty() || self.name.chars().count() > MAX_NAME_CHARS {
            return Err(MailError::Format("group name"));
        }
        if !(2..=MAX_MEMBERS).contains(&self.members.len()) {
            return Err(MailError::Format("group members"));
        }
        let (mut accounts, mut addresses) = (BTreeSet::new(), BTreeSet::new());
        for m in &self.members {
            let address_ok = parse_sign_in(&m.address)
                .is_some_and(|(name, handle)| account_key(&name, &handle) == m.address);
            if !valid_account(&m.account)
                || !address_ok
                || m.mail.generation == 0
                || m.mail.public_bytes().is_none()
                || !accounts.insert(m.account.as_str())
                || !addresses.insert(m.address.as_str())
            {
                return Err(MailError::Format("group members"));
            }
        }
        if !accounts.contains(self.starter.as_str()) {
            return Err(MailError::Format("group starter"));
        }
        Ok(())
    }

    /// The member with the public id `account`, if on the list.
    pub fn member(&self, account: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.account == account)
    }
}

impl Group {
    /// Checks the bounds and what goes with the mark: a valid id, a version from 1, a
    /// mark of at most 32 characters of `a–z` and `_`; the secret (32 bytes) in an
    /// invite and nowhere else; the list (checked) in an invite, a list and a removal;
    /// and with a list, at most [`MAX_LIST_TEXT_BYTES`] of the letter's other content
    /// (`content_bytes`: its text, quote and attachments, as
    /// [`crate::mail::Letter::check`] counts them).
    pub fn check(&self, content_bytes: usize) -> Result<(), MailError> {
        if !valid_letter_id(&self.id) {
            return Err(MailError::Format("group id"));
        }
        if self.version == 0 {
            return Err(MailError::Format("group version"));
        }
        let mark = self.mark.as_deref();
        if mark.is_some_and(|m| {
            m.is_empty()
                || m.len() > MAX_MARK_CHARS
                || !m.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }) {
            return Err(MailError::Format("group mark"));
        }
        let invite = mark == Some(INVITE);
        match &self.secret {
            Some(secret) if invite && secret_from_text(secret).is_some() => {}
            None if !invite => {}
            _ => return Err(MailError::Format("group secret")),
        }
        let needs_list = matches!(mark, Some(INVITE | LIST | REMOVED));
        match &self.list {
            Some(list) => {
                list.check()?;
                if content_bytes > MAX_LIST_TEXT_BYTES {
                    return Err(MailError::Format("text"));
                }
            }
            None if needs_list => return Err(MailError::Format("group list")),
            None => {}
        }
        Ok(())
    }

    /// The secret's bytes, if the letter carries a valid one (an invite).
    pub fn secret_bytes(&self) -> Option<[u8; SECRET_LEN]> {
        secret_from_text(self.secret.as_deref()?)
    }
}

/// The secret's text in a letter: base64url without padding.
pub fn secret_text(secret: &[u8; SECRET_LEN]) -> String {
    URL_SAFE_NO_PAD.encode(secret)
}

/// The secret of its [`secret_text`], or `None` if it is not [`SECRET_LEN`] bytes of
/// base64url without padding.
pub fn secret_from_text(text: &str) -> Option<[u8; SECRET_LEN]> {
    decode_exact(text)
}

/// The pass of the member with the public id `member` in the group of `secret`:
/// `HMAC-SHA256(key = secret, "shelfgauge group pass v1" ‖ 0 ‖ member)`.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::group::{pass, pass_hash, pass_text};
///
/// let (olga, ivan) = ([1; 16], [2; 16]);
/// assert_ne!(pass(&[7; 32], &olga), pass(&[7; 32], &ivan));
/// assert_ne!(pass(&[7; 32], &olga), pass(&[8; 32], &olga));
/// // The hub keeps only the hash of the pass's text.
/// let text = pass_text(&pass(&[7; 32], &olga));
/// assert_eq!(text.len(), 43);
/// assert_eq!(pass_hash(&text).len(), 32);
/// ```
pub fn pass(secret: &[u8; SECRET_LEN], member: &[u8; ID_LEN]) -> [u8; PASS_LEN] {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(secret)
        .expect("HMAC takes keys of any length");
    mac.update(PASS_LABEL);
    mac.update(&[0]);
    mac.update(member);
    mac.finalize().into_bytes().into()
}

/// A pass's text as sent to the hub: base64url without padding.
pub fn pass_text(pass: &[u8; PASS_LEN]) -> String {
    URL_SAFE_NO_PAD.encode(pass)
}

/// Whether `text` is a pass's text: 32 bytes of base64url without padding.
pub fn valid_pass_text(text: &str) -> bool {
    text.len() == 43 && decode_exact::<PASS_LEN>(text).is_some()
}

/// The SHA-256 of a pass's text exactly as sent: what the hub keeps of it.
pub fn pass_hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(n: u8) -> Member {
        Member {
            account: account_hex(&[n; 16]),
            address: format!("person{n}.smiths"),
            mail: MemberKey {
                generation: 1,
                public: URL_SAFE_NO_PAD.encode([n; 32]),
            },
            extra: BTreeMap::new(),
        }
    }

    fn list(n: u8) -> List {
        List {
            name: "Readers of Melville".into(),
            starter: account_hex(&[1; 16]),
            members: (1..=n).map(member).collect(),
            extra: BTreeMap::new(),
        }
    }

    fn group(mark: Option<&str>) -> Group {
        Group {
            id: "g1".into(),
            version: 1,
            mark: mark.map(str::to_owned),
            secret: None,
            list: None,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn a_list_is_checked() {
        assert_eq!(list(2).check(), Ok(()));
        assert_eq!(list(MAX_MEMBERS as u8).check(), Ok(()));
        let bad = |f: &dyn Fn(&mut List), why: &'static str| {
            let mut l = list(3);
            f(&mut l);
            assert_eq!(l.check(), Err(MailError::Format(why)));
        };
        bad(&|l| l.members.truncate(1), "group members");
        bad(
            &|l| l.members = (1..=MAX_MEMBERS as u8 + 1).map(member).collect(),
            "group members",
        );
        bad(&|l| l.name = " ".into(), "group name");
        bad(&|l| l.name = "n".repeat(MAX_NAME_CHARS + 1), "group name");
        bad(&|l| l.starter = account_hex(&[9; 16]), "group starter");
        bad(
            &|l| l.members[2].account = l.members[1].account.clone(),
            "group members",
        );
        bad(
            &|l| l.members[2].address = l.members[1].address.clone(),
            "group members",
        );
        bad(&|l| l.members[1].account = "AB".repeat(16), "group members");
        bad(&|l| l.members[1].mail.generation = 0, "group members");
        bad(
            &|l| l.members[1].mail.public = "short".into(),
            "group members",
        );
        // A person is name.library, normalized, without the hub; a library is none.
        for address in [
            "smiths",
            "Person2.smiths",
            "person2.smiths@hub.example",
            "@person2.smiths",
        ] {
            bad(&|l| l.members[1].address = address.into(), "group members");
        }
        let mut l = list(3);
        l.name = "Ч".repeat(MAX_NAME_CHARS);
        assert_eq!(l.check(), Ok(()));
    }

    #[test]
    fn marks_go_with_their_parts() {
        let text = "Hello".len();
        assert_eq!(group(None).check(text), Ok(()));
        assert_eq!(group(Some(JOINED)).check(text), Ok(()));
        assert_eq!(group(Some("a_later_mark")).check(text), Ok(()));
        for bad in ["", "Invite", "in vite", &"m".repeat(33)] {
            assert_eq!(
                group(Some(bad)).check(text),
                Err(MailError::Format("group mark")),
                "{bad}"
            );
        }
        // The secret only in an invite, and the invite with the secret and the list.
        let mut invite = group(Some(INVITE));
        invite.list = Some(list(3));
        assert_eq!(invite.check(text), Err(MailError::Format("group secret")));
        invite.secret = Some(secret_text(&[5; 32]));
        assert_eq!(invite.check(text), Ok(()));
        assert_eq!(invite.secret_bytes(), Some([5; 32]));
        invite.secret = Some("c2hvcnQ".into());
        assert_eq!(invite.check(text), Err(MailError::Format("group secret")));
        let mut joined = group(Some(JOINED));
        joined.secret = Some(secret_text(&[5; 32]));
        assert_eq!(joined.check(text), Err(MailError::Format("group secret")));
        for mark in [INVITE, LIST, REMOVED] {
            let mut g = group(Some(mark));
            if mark == INVITE {
                g.secret = Some(secret_text(&[5; 32]));
            }
            assert_eq!(
                g.check(text),
                Err(MailError::Format("group list")),
                "{mark}"
            );
            g.list = Some(list(2));
            assert_eq!(g.check(text), Ok(()), "{mark}");
            // A letter with the list keeps its text within the smaller bound.
            assert_eq!(
                g.check(MAX_LIST_TEXT_BYTES + 1),
                Err(MailError::Format("text"))
            );
        }
        let mut g = group(None);
        g.version = 0;
        assert_eq!(g.check(text), Err(MailError::Format("group version")));
        g.version = 1;
        g.id = "a/b".into();
        assert_eq!(g.check(text), Err(MailError::Format("group id")));
    }

    #[test]
    fn a_pass_is_bound_to_the_secret_and_the_member() {
        let p = pass(&[7; 32], &[1; 16]);
        assert_eq!(p, pass(&[7; 32], &[1; 16]));
        assert_ne!(p, pass(&[7; 32], &[2; 16]));
        assert_ne!(p, pass(&[6; 32], &[1; 16]));
        let text = pass_text(&p);
        assert!(valid_pass_text(&text));
        assert!(!valid_pass_text(&text[1..]));
        assert!(!valid_pass_text(&format!("{}=", &text[..42])));
        assert_eq!(
            pass_hash(&text),
            <[u8; 32]>::from(Sha256::digest(text.as_bytes()))
        );
        // Not the bare HMAC of the id under the secret: the label is in it.
        let mut bare = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&[7; 32]).unwrap();
        bare.update(&[1; 16]);
        assert_ne!(<[u8; 32]>::from(bare.finalize().into_bytes()), p);
    }
}
