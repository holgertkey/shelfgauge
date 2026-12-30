//! Access and book requests to libraries of other hubs, and the answers back (V3 Phase
//! 58.1): what [`super::network`]'s signed calls carry besides the look-up of a library.
//!
//! - **`mailbox`**, **`withdraw`**: the hub of a person writes their sealed record into a
//!   mailbox here, or takes it back. It stamps who they are and has checked them
//!   (probation, their day's limits); this hub believes the stamp for people of that hub
//!   only, and applies the limits of `[lending]` to each of them again.
//! - **`reply`**: the hub of a library writes with a reply token into an account here (or
//!   deletes what it wrote). A token is taken only from the hub and library it was given
//!   to.
//! - **`person`**, **`letter`** (V3 Phase 58.2): the look-up of a person's mail key, and a
//!   letter to a person or a library here, from a person or a library there
//!   ([`super::mail`] on who may write). The answer to a person's letter says who got it,
//!   so that the writer's hub lets their answer in; when it gets lost, that comes with the
//!   letter sent again.
//! - **`keep`**, **`release`**: the hub of a library renews reply tokens, or gives them up.
//!   A token left out of the answer to `keep` is gone.
//! - **`revoke`**: the hub of a person says that a reply token is gone. Like `release` it
//!   is told once, without waiting for it: a lost call is made good by the next `keep`,
//!   and by the token's expiry.
//!
//! A party of another hub is always named by its hub (the caller's name, or the call's
//! receiver) and its own id there, never by a bare id.
//!
//! The person's hub registers the reply token before it sends the request, so an answer
//! finds it even when the word that the request arrived gets lost. That case is
//! [`HubError::PeerUnreachable`] (*unknown*): the person sends the same record again, and
//! learns whether it waits or was `handled`.
//!
//! What another hub answers about a library's own call never ends more than what it is
//! about ([`for_library`]): only [`HubError::TokenGone`] reaches the library as `401`.
//!
//! Never logged: tokens, record ids, and who writes to which hub or library.

use std::collections::HashMap;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shelfgauge_core::address::{Address, Here, parse};
use shelfgauge_core::mailbox::{BOOK_REQUEST, KINDS, valid_record_id};

use super::api::{decode, token_hash};
use super::held::Topic;
use super::mail::{self, MailKey};
use super::mailbox::{self, Ended, GivenToken, NewRecord, Stamp, Writer};
use super::operator::OutwardEvent;
use super::store::{self, DAY};
use super::{AccountId, HubError, HubState};

pub(super) const MAILBOX: &str = "mailbox";
pub(super) const WITHDRAW: &str = "withdraw";
pub(super) const REPLY: &str = "reply";
pub(super) const KEEP: &str = "keep";
pub(super) const RELEASE: &str = "release";
pub(super) const REVOKE: &str = "revoke";
pub(super) const PERSON: &str = "person";
pub(super) const LETTER: &str = "letter";

/// Who writes, as their hub stamps them: ids and address (`name.handle`) there.
#[derive(Debug, Serialize, Deserialize)]
struct SenderStamp {
    account: String,
    library: String,
    address: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct MailboxOp {
    library: String,
    kind: String,
    id: String,
    data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
    sender: SenderStamp,
}

#[derive(Debug, Serialize, Deserialize)]
struct MailboxAnswer {
    expires_at: i64,
    new: bool,
    #[serde(default)]
    handled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct WithdrawOp {
    library: String,
    id: String,
    account: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct WithdrawAnswer {
    withdrawn: bool,
}

/// `data` left out deletes the record.
#[derive(Debug, Serialize, Deserialize)]
struct ReplyOp {
    library: String,
    hash: String,
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
}

/// `seq` is `null` when there was nothing to delete.
#[derive(Debug, Serialize, Deserialize)]
struct ReplyAnswer {
    seq: Option<i64>,
}

/// The tokens of `keep` and `release`.
#[derive(Debug, Serialize, Deserialize)]
struct TokensOp {
    library: String,
    hashes: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TokenAnswer {
    hash: String,
    expires_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct KeepAnswer {
    tokens: Vec<TokenAnswer>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RevokeOp {
    hash: String,
}

/// A mail key in a call.
#[derive(Debug, Serialize, Deserialize)]
struct KeyText {
    generation: u32,
    public: String,
}

impl KeyText {
    fn of(key: &MailKey) -> Self {
        Self {
            generation: key.generation,
            public: text(&key.public),
        }
    }

    fn key(&self) -> Option<MailKey> {
        let public = URL_SAFE_NO_PAD.decode(&self.public).ok()?;
        Some(MailKey {
            generation: self.generation,
            public: public.try_into().ok()?,
        })
    }
}

/// A person of the receiving hub by their address there (`name.handle`), or by their id.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PersonOp {
    Address(String),
    Account(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct PersonAnswer {
    #[serde(flatten)]
    person: SenderStamp,
    mail: Option<KeyText>,
}

/// `to` is a library when `to_library`. With `from_library` the sender is one: `account`
/// is its id too, `address` its handle.
#[derive(Debug, Serialize, Deserialize)]
struct LetterOp {
    to: String,
    #[serde(default)]
    to_library: bool,
    id: String,
    generation: u32,
    data: String,
    #[serde(default)]
    from_library: bool,
    /// The sender's day is used up: only a letter that is there already is answered.
    #[serde(default)]
    spent: bool,
    sender: SenderStamp,
    mail: KeyText,
}

/// `to`: the person who got it.
#[derive(Debug, Serialize, Deserialize)]
struct LetterAnswer {
    delivered_at: i64,
    new: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<SenderStamp>,
}

/// An answer of another hub; one that is not readable is as good as none.
fn read<T: serde::de::DeserializeOwned>(answer: Value) -> Result<T, HubError> {
    serde_json::from_value(answer).map_err(|_| HubError::PeerUnreachable)
}

fn body<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HubError> {
    serde_json::from_value(value).map_err(|_| HubError::BadRequest("not a body of this call"))
}

fn text(hash: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(hash)
}

fn public_id(id: &str) -> Result<AccountId, HubError> {
    id.parse()
        .map_err(|_| HubError::BadRequest("not a public id"))
}

/// What the failure of a call to another hub is to the library it was made for: a token
/// that is gone, or something about that one person's hub (never about the library's own
/// standing here, which would stop its whole round).
fn for_library(e: HubError) -> HubError {
    match e {
        HubError::TokenGone => HubError::Unauthorized,
        HubError::PeerDenied | HubError::PeerKeyChanged | HubError::PeerUnreachable => e,
        e if e.status_and_code().0.is_server_error() => e,
        _ => HubError::PeerRefused,
    }
}

/// [`for_library`] for a letter: what is about the letter or its recipient is told as it
/// is; that hub's limits and pauses hold up letters to its people only, and no answer to a
/// letter is about a reply token.
fn for_letter(e: HubError) -> HubError {
    match e {
        HubError::NotFound | HubError::AddressGone => HubError::NoSuchAddress,
        HubError::StaleKeys
        | HubError::NoMailKey
        | HubError::NoSuchAddress
        | HubError::NoReplyAllowance
        | HubError::NotAllowed
        | HubError::TooLarge
        | HubError::Quota(_) => e,
        HubError::MailPaused(_) | HubError::TokenGone => HubError::PeerRefused,
        e => for_library(e),
    }
}

/// A letter to another hub.
#[derive(Debug)]
pub(super) struct Letter {
    /// The recipient's public id there.
    pub to: AccountId,
    pub id: String,
    /// The generation of the recipient's key it is sealed to.
    pub generation: u32,
    /// The generation of the sender's key it is sealed with.
    pub from_generation: u32,
    pub data: Vec<u8>,
}

/// What became of a [`Letter`].
#[derive(Debug, Clone, Copy)]
pub(super) struct Taken {
    pub at: i64,
    pub new: bool,
    /// The recipient was a new correspondent of the sender.
    pub new_correspondent: bool,
}

/// An account of this hub that writes to another one.
#[derive(Debug, Clone, Copy)]
pub(super) struct Person {
    pub account: i64,
    pub library: i64,
}

impl HubState {
    /// Writes `record` of `person` into the mailbox of a library of the hub `hub`; the
    /// answer to their device: `{expires_at}`, with `handled: true` when the record is no
    /// longer open there.
    pub(super) async fn mailbox_elsewhere(
        &self,
        person: Person,
        hub: &str,
        record: NewRecord,
    ) -> Result<Value, HubError> {
        let config = self.config();
        let Person { account, library } = person;
        let book = record.kind == BOOK_REQUEST;
        if book && !config.lending.outsiders {
            return Err(HubError::SharingOff);
        }
        let now = self.now();
        let (given, checks) = (record.reply, config.clone());
        // Whether it is a resend, which the used-up day does not refuse.
        let (sender, again) = self
            .read(move |conn| {
                store::check_mail_pause(conn, now)?;
                mailbox::check_probation(conn, library, &checks, now)?;
                Ok((
                    super::api::store_person(conn, account)?,
                    match given {
                        Some(hash) => mailbox::gave_token(conn, account, &hash)?,
                        None => false,
                    },
                ))
            })
            .await?;
        let day = Instant::now();
        if !again {
            (self.0.access_requests.check(account, day)).map_err(HubError::RateLimited)?;
        }
        (self.0.network.by_account.begin(account, day)).map_err(HubError::RateLimited)?;
        let peer = self.reach(hub, account).await?;
        let (peer_id, to) = (peer.id, record.library);
        // The most a request waits here; the library's hub says how long it does.
        let until = now + i64::from(config.lending.access_request_days) * DAY;
        let registered = match given {
            None => false,
            Some(hash) => {
                self.db(move |conn| {
                    mailbox::give_token(conn, account, (peer_id, &to), &hash, until, now)
                })
                .await?
            }
        };
        let op = MailboxOp {
            library: to.to_string(),
            kind: record.kind,
            id: record.id,
            data: URL_SAFE_NO_PAD.encode(&record.data),
            reply: given.as_ref().map(text),
            sender: SenderStamp {
                account: sender.public_id.to_string(),
                library: sender.library_public.to_string(),
                address: sender.address,
            },
        };
        let answer = match self.call(&peer, account, MAILBOX, op).await {
            Ok(answer) => read::<MailboxAnswer>(answer),
            Err(e) => Err(e),
        };
        // The request does not wait there: nobody will answer with the token given now.
        // After no answer it may wait, and the token stays.
        let dead = match &answer {
            Ok(answer) => answer.handled,
            Err(e) => !matches!(e, HubError::PeerUnreachable),
        };
        if let Some(hash) = given {
            let most = now + i64::from(config.lending.grant_reply_days) * DAY;
            let until = answer.as_ref().ok().map(|a| a.expires_at.min(most));
            self.db(move |conn| {
                if dead && registered {
                    mailbox::revoke(conn, account, &hash)?;
                } else if let Some(until) = until {
                    mailbox::extend_token(conn, account, &hash, until)?;
                }
                Ok(())
            })
            .await?;
        }
        let answer = answer?;
        if answer.new {
            self.0.access_requests.count(account);
            if !book {
                self.count_outward(library, OutwardEvent::RequestSent);
            }
        }
        tracing::debug!("mailbox record sent to another hub");
        let mut told = json!({ "expires_at": answer.expires_at });
        if answer.handled {
            told["handled"] = json!(true);
        }
        Ok(told)
    }

    /// Withdraws the record `id` that `account` wrote into the mailbox of `library` of the
    /// hub `hub`; the reply token `reply` given with it is gone here at once, whatever that
    /// hub answers.
    pub(super) async fn withdraw_elsewhere(
        &self,
        account: i64,
        hub: &str,
        library: AccountId,
        id: String,
        reply: Option<[u8; 32]>,
    ) -> Result<bool, HubError> {
        let sender = self
            .db(move |conn| {
                if let Some(hash) = reply {
                    mailbox::revoke(conn, account, &hash)?;
                }
                super::api::store_person(conn, account)
            })
            .await?;
        (self.0.network.withdrawals)
            .begin(account, Instant::now())
            .map_err(HubError::RateLimited)?;
        let op = WithdrawOp {
            library: library.to_string(),
            id,
            account: sender.public_id.to_string(),
        };
        let answer = self.forward(hub, account, WITHDRAW, op).await?;
        Ok(read::<WithdrawAnswer>(answer)?.withdrawn)
    }

    /// Writes (`data` `None`: deletes) the record `id` with the reply token `hash`, which a
    /// person of the hub `hub` gave to `lender`; the record's sequence number there.
    pub(super) async fn reply_elsewhere(
        &self,
        lender: i64,
        hub: &str,
        hash: [u8; 32],
        id: String,
        data: Option<Vec<u8>>,
    ) -> Result<Option<i64>, HubError> {
        let library = self.public_id_of(lender).await?;
        let op = ReplyOp {
            library,
            hash: text(&hash),
            id,
            data: data.map(|d| URL_SAFE_NO_PAD.encode(d)),
        };
        let answer = match self.forward(hub, -lender, REPLY, op).await {
            Ok(answer) => read::<ReplyAnswer>(answer),
            Err(e) => Err(e),
        };
        if matches!(answer, Err(HubError::TokenGone)) {
            self.db(move |conn| mailbox::release_tokens(conn, lender, &[hash]))
                .await?;
        }
        Ok(answer.map_err(for_library)?.seq)
    }

    /// Renews the tokens `asked` that people of other hubs gave to `library`, each at the
    /// hub it comes from, all hubs at once. Those left: a hub that gives no answer leaves
    /// its people's tokens as they are.
    pub(super) async fn keep_elsewhere(
        &self,
        library: i64,
        asked: Vec<(String, GivenToken)>,
    ) -> Result<Vec<GivenToken>, HubError> {
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let own = self.public_id_of(library).await?;
        let most = self.now() + i64::from(self.config().lending.grant_reply_days) * DAY;
        let mut hubs: HashMap<String, Vec<GivenToken>> = HashMap::new();
        for (hub, token) in asked {
            hubs.entry(hub).or_default().push(token);
        }
        let mut calls = tokio::task::JoinSet::new();
        for (hub, tokens) in hubs {
            let (state, own) = (self.clone(), own.clone());
            calls.spawn(async move {
                let op = TokensOp {
                    library: own,
                    hashes: tokens.iter().map(|t| text(&t.hash)).collect(),
                };
                let kept = match state.forward(&hub, -library, KEEP, op).await {
                    Ok(answer) => read::<KeepAnswer>(answer),
                    Err(e) => Err(e),
                };
                let Ok(kept) = kept else {
                    return Ok(tokens);
                };
                let kept: Vec<GivenToken> = (kept.tokens.iter())
                    .filter_map(|t| {
                        Some(GivenToken {
                            hash: token_hash(&t.hash).ok()?,
                            expires_at: t.expires_at,
                        })
                    })
                    .collect();
                state
                    .db(move |conn| mailbox::confirm_tokens(conn, library, &tokens, &kept, most))
                    .await
            });
        }
        let mut left = Vec::new();
        while let Some(done) = calls.join_next().await {
            left.extend(done.map_err(std::io::Error::other)??);
        }
        Ok(left)
    }

    /// Tells the hubs of the `ended` tokens that they are gone, once and without waiting:
    /// `library` gave them up.
    pub(super) async fn tell_released(
        &self,
        library: i64,
        ended: &[Ended],
    ) -> Result<(), HubError> {
        let mut hubs: HashMap<&str, Vec<String>> = HashMap::new();
        for token in ended {
            if let Some(hub) = &token.hub {
                hubs.entry(hub).or_default().push(text(&token.hash));
            }
        }
        if hubs.is_empty() {
            return Ok(());
        }
        let own = self.public_id_of(library).await?;
        for (hub, hashes) in hubs {
            let library_id = own.clone();
            let op = TokensOp {
                library: library_id,
                hashes,
            };
            self.tell(hub, -library, RELEASE, op);
        }
        Ok(())
    }

    /// Tells the hub of the library that a token of `account` was given to that it is gone.
    pub(super) fn tell_revoked(&self, account: i64, ended: &Ended) {
        if let Some(hub) = &ended.hub {
            let op = RevokeOp {
                hash: text(&ended.hash),
            };
            self.tell(hub, account, REVOKE, op);
        }
    }

    fn tell(&self, hub: &str, by: i64, op: &'static str, body: impl Serialize + Send + 'static) {
        let (state, hub) = (self.clone(), hub.to_owned());
        tokio::spawn(async move {
            if state.forward(&hub, by, op, body).await.is_err() {
                tracing::debug!(op, "another hub was not told");
            }
        });
    }

    /// The person `wanted` of the hub `hub`, looked up for `by` (an account, or a library as
    /// its negative number), who has been counted; their mail key is in the stamp.
    pub(super) async fn person_elsewhere(
        &self,
        by: i64,
        hub: &str,
        wanted: PersonOp,
    ) -> Result<Stamp, HubError> {
        let peer = self.reach(hub, by).await?;
        let answer: PersonAnswer = read(self.call(&peer, by, PERSON, &wanted).await?)?;
        let unusable = |_| HubError::PeerUnreachable;
        let same = match &wanted {
            PersonOp::Address(address) => *address == answer.person.address,
            PersonOp::Account(id) => *id == answer.person.account,
        };
        if !same {
            return Err(HubError::PeerUnreachable);
        }
        let mut stamp = stamp_of(&answer.person, (peer.id, hub), false).map_err(unusable)?;
        stamp.mail = match &answer.mail {
            None => None,
            Some(key) => Some(key.key().ok_or(HubError::PeerUnreachable)?),
        };
        Ok(stamp)
    }

    /// Passes `letter` of `person` on to a person of the hub `hub`, or to a library there
    /// (`library`). `budget` is what the day leaves them.
    pub(super) async fn letter_elsewhere(
        &self,
        person: Person,
        hub: &str,
        library: bool,
        letter: Letter,
        budget: mail::Budget,
    ) -> Result<Taken, HubError> {
        let config = self.config();
        let Person {
            account,
            library: own,
        } = person;
        let now = self.now();
        let (name, to, generation) = (hub.to_owned(), letter.to, letter.from_generation);
        let until = now + i64::from(config.mail.library_reply_days) * DAY;
        let (sender, key, spent) = self
            .read(move |conn| {
                store::check_mail_pause(conn, now)?;
                mailbox::check_probation(conn, own, &config, now)?;
                let key = super::api::sender_key(conn, account, generation)?;
                let new = !library && mail::new_elsewhere(conn, account, (&name, &to), &config)?;
                let spent = !budget.letter || new && !budget.new_correspondent;
                Ok((super::api::store_person(conn, account)?, key, spent))
            })
            .await?;
        (self.0.network.by_account)
            .begin(account, Instant::now())
            .map_err(HubError::RateLimited)?;
        let peer = self.reach(hub, account).await?;
        let peer_id = peer.id;
        // Before the call: its reply may come although the answer to this gets lost.
        let first = library
            && self
                .db(move |conn| mail::await_letters(conn, account, peer_id, &to, until))
                .await?;
        let op = LetterOp {
            to: to.to_string(),
            to_library: library,
            id: letter.id,
            generation: letter.generation,
            data: URL_SAFE_NO_PAD.encode(&letter.data),
            from_library: false,
            spent,
            sender: SenderStamp {
                account: sender.public_id.to_string(),
                library: sender.library_public.to_string(),
                address: sender.address,
            },
            mail: KeyText::of(&key),
        };
        let answer = match self.call(&peer, account, LETTER, op).await {
            Ok(answer) => read::<LetterAnswer>(answer),
            Err(e) => Err(e),
        };
        if first && matches!(&answer, Err(e) if !matches!(e, HubError::PeerUnreachable)) {
            self.db(move |conn| mail::await_no_letters(conn, account, peer_id, &to))
                .await?;
        }
        let answer = answer.map_err(|e| match e {
            HubError::MailLimit(_) if spent => HubError::MailLimit(std::time::Duration::ZERO),
            e => e,
        })?;
        let mut new_correspondent = false;
        if !library {
            let unusable = |_| HubError::PeerUnreachable;
            let got = answer.to.as_ref().ok_or(HubError::PeerUnreachable)?;
            let got = stamp_of(got, (peer_id, hub), false).map_err(unusable)?;
            if got.account != to {
                return Err(HubError::PeerUnreachable);
            }
            new_correspondent = self
                .db(move |conn| mail::wrote_elsewhere(conn, account, &got, now))
                .await?;
        }
        Ok(Taken {
            // Now, not the time before the call: the other hub took it since.
            at: answer.delivered_at.clamp(0, self.now()),
            new: answer.new,
            new_correspondent,
        })
    }

    /// Passes `letter` of `library` on to a person of the hub `hub`: its reply to the
    /// mailbox letter `in_reply_to`, or an automatic one (`None`), if it may write to them.
    pub(super) async fn library_letter_elsewhere(
        &self,
        library: i64,
        hub: &str,
        letter: Letter,
        in_reply_to: Option<String>,
        letter_left: bool,
    ) -> Result<Taken, HubError> {
        let now = self.now();
        let (name, to, generation) = (hub.to_owned(), letter.to, letter.from_generation);
        let sender = self
            .read(move |conn| {
                store::check_mail_pause(conn, now)?;
                may_write(conn, library, (&name, &to), in_reply_to.as_deref(), now)?;
                let sender = super::api::library_sender(conn, library, generation)?;
                Ok(sender)
            })
            .await?;
        self.begin_library_call(library)?;
        let id = sender.public_id.to_string();
        let op = LetterOp {
            to: to.to_string(),
            to_library: false,
            id: letter.id,
            generation: letter.generation,
            data: URL_SAFE_NO_PAD.encode(&letter.data),
            from_library: true,
            spent: !letter_left,
            sender: SenderStamp {
                account: id.clone(),
                library: id,
                address: sender.handle,
            },
            mail: KeyText::of(&sender.key),
        };
        let answer = match self.forward(hub, -library, LETTER, op).await {
            Ok(answer) => read::<LetterAnswer>(answer),
            Err(e) => Err(e),
        };
        let answer = answer.map_err(|e| match e {
            HubError::MailLimit(_) if !letter_left => e,
            e => for_letter(e),
        })?;
        Ok(Taken {
            // Now, not the time before the call: the other hub took it since.
            at: answer.delivered_at.clamp(0, self.now()),
            new: answer.new,
            new_correspondent: false,
        })
    }

    /// The mail key now of the person `account` of the hub `hub`, for `library`, which may
    /// write to them.
    pub(super) async fn library_key_elsewhere(
        &self,
        library: i64,
        hub: &str,
        account: AccountId,
    ) -> Result<MailKey, HubError> {
        let (name, now) = (hub.to_owned(), self.now());
        self.read(move |conn| may_write(conn, library, (&name, &account), None, now))
            .await?;
        self.begin_library_call(library)?;
        let wanted = PersonOp::Account(account.to_string());
        let found = (self.person_elsewhere(-library, hub, wanted).await).map_err(for_letter)?;
        found.mail.ok_or(HubError::NoMailKey)
    }

    /// Counts a call about a letter of `library` to another hub. Past the day the letter
    /// waits alone (`rate_limited`), and those within this hub go on.
    fn begin_library_call(&self, library: i64) -> Result<(), HubError> {
        (self.0.network.library_calls)
            .begin(library, Instant::now())
            .map_err(HubError::RateLimited)
    }

    async fn public_id_of(&self, library: i64) -> Result<String, HubError> {
        self.read(move |conn| super::library_keys::public_id(conn, library))
            .await
    }

    /// Carries out the call `op` of the hub `peer` (its number and name), whose signature,
    /// time and allowance are checked.
    pub(super) async fn carry_out(
        &self,
        peer: (i64, &str),
        op: &str,
        value: Value,
    ) -> Result<Value, HubError> {
        match op {
            MAILBOX => self.take_record(peer, body(value)?).await,
            WITHDRAW => self.take_withdrawal(peer.0, body(value)?).await,
            REPLY => self.take_reply(peer.0, body(value)?).await,
            PERSON => self.take_person(body(value)?).await,
            LETTER => self.take_letter(peer, body(value)?).await,
            KEEP | RELEASE => self.take_tokens(peer.0, op == KEEP, body(value)?).await,
            REVOKE => {
                let hash = token_hash(&body::<RevokeOp>(value)?.hash)?;
                self.db(move |conn| mailbox::revoke_remote(conn, peer.0, &hash))
                    .await?;
                Ok(json!({}))
            }
            _ => Err(HubError::Unsupported),
        }
    }

    async fn take_record(
        &self,
        (peer, hub): (i64, &str),
        op: MailboxOp,
    ) -> Result<Value, HubError> {
        if !KINDS.contains(&op.kind.as_str()) {
            return Err(HubError::Unsupported);
        }
        if !valid_record_id(&op.id) {
            return Err(HubError::BadRequest("invalid record id"));
        }
        let stamp = stamp_of(&op.sender, (peer, hub), false)?;
        let config = self.config();
        let max = config.lending.max_record_bytes as usize;
        let book = op.kind == BOOK_REQUEST;
        if book && op.reply.is_some() {
            return Err(HubError::BadRequest(
                "a book request goes with no reply token",
            ));
        }
        let record = NewRecord {
            library: op.library.parse().map_err(|_| HubError::NoSuchAddress)?,
            kind: op.kind,
            id: op.id,
            data: decode(&op.data, max, "invalid record data")?,
            reply: op.reply.as_deref().map(token_hash).transpose()?,
        };
        let requests = &self.0.network.remote_requests;
        let key = (peer, *stamp.account.as_bytes());
        let limited = requests.check(key, Instant::now()).err();
        let (new_allowed, now) = (limited.is_none(), self.now());
        let written = self
            .db(move |conn| {
                store::check_mail_pause(conn, now)?;
                let writer = Writer::Elsewhere(stamp);
                mailbox::write(conn, &writer, &record, new_allowed, &config, now)
            })
            .await
            .map_err(|e| match (e, limited) {
                (HubError::RateLimited(_), Some(wait)) => HubError::RateLimited(wait),
                (e, _) => e,
            })?;
        if written.new {
            requests.count(key);
            self.0.held.signal(Topic::Requests(written.library));
            self.count_outward(written.library, OutwardEvent::MailboxReceived);
        }
        tracing::debug!("mailbox record of another hub written");
        Ok(json!(MailboxAnswer {
            expires_at: written.expires_at,
            new: written.new,
            handled: written.handled,
        }))
    }

    async fn take_person(&self, op: PersonOp) -> Result<Value, HubError> {
        let own = self.config().network_name().ok_or(HubError::NoExchange)?;
        let found = self
            .read(move |conn| {
                let found = match op {
                    PersonOp::Account(id) => {
                        mail::person_by_id(conn, &public_id(&id)?)?.ok_or(false)
                    }
                    PersonOp::Address(address) => {
                        let address = address_of(&address, &own, false)?;
                        let (name, handle) = address.split_once('.').expect("name.handle");
                        match mail::person(conn, handle, name)? {
                            Some(person) => Ok(person),
                            None => Err(store::address_held(conn, handle, Some(name))?),
                        }
                    }
                };
                match found {
                    Ok(person) => Ok(PersonAnswer {
                        mail: (mail::key_of(conn, person.account)?.as_ref()).map(KeyText::of),
                        person: stamped(person),
                    }),
                    Err(true) => Err(HubError::AddressGone),
                    Err(false) => Err(HubError::NoSuchAddress),
                }
            })
            .await?;
        Ok(json!(found))
    }

    async fn take_letter(&self, (peer, hub): (i64, &str), op: LetterOp) -> Result<Value, HubError> {
        if !shelfgauge_core::mail::valid_letter_id(&op.id) {
            return Err(HubError::BadRequest("invalid letter id"));
        }
        if op.from_library && op.to_library {
            return Err(HubError::BadRequest("a library writes to people only"));
        }
        let key = (op.mail.key()).ok_or(HubError::BadRequest("invalid key"))?;
        let mut stamp = stamp_of(&op.sender, (peer, hub), op.from_library)?;
        stamp.mail = Some(key);
        let config = self.config();
        let max = config.mail.max_letter_bytes as usize;
        let data = decode(&op.data, max, "invalid letter")?;
        let to: AccountId = op.to.parse().map_err(|_| HubError::NoSuchAddress)?;
        let network = &self.0.network;
        let person = (!op.from_library).then_some((peer, *stamp.account.as_bytes()));
        let library = (peer, *stamp.library.as_bytes());
        let day = Instant::now();
        let limited = person
            .and_then(|key| network.remote_letters.check(key, day).err())
            .or_else(|| network.remote_library_letters.check(library, day).err());
        let (left, now) = (limited.is_none() && !op.spent, self.now());
        let answer = if op.to_library {
            let record = NewRecord {
                library: to,
                kind: mail::LETTER_KIND.into(),
                id: op.id,
                data,
                reply: None,
            };
            self.db(move |conn| {
                store::check_mail_pause(conn, now)?;
                let writer = Writer::Elsewhere(stamp);
                mailbox::write(conn, &writer, &record, left, &config, now)
            })
            .await
            .map(|written| {
                if written.new {
                    self.0.held.signal(Topic::Requests(written.library));
                    self.count_outward(written.library, OutwardEvent::MailboxReceived);
                }
                LetterAnswer {
                    delivered_at: now,
                    new: written.new,
                    to: None,
                }
            })
        } else {
            let sender = mail::Sender::Elsewhere {
                hub: hub.to_owned(),
                library: op.from_library,
                stamp,
            };
            let budget = mail::Budget {
                letter: left,
                new_correspondent: false,
            };
            self.db(move |conn| {
                store::check_mail_pause(conn, now)?;
                let recipient = mail::person_by_id(conn, &to)?.ok_or(HubError::NoSuchAddress)?;
                let delivered = mail::deliver(
                    conn,
                    &sender,
                    &recipient,
                    &op.id,
                    op.generation,
                    data,
                    budget,
                    &config,
                    now,
                )?;
                Ok((delivered, recipient))
            })
            .await
            .map(|(delivered, recipient)| {
                if delivered.new {
                    self.0.held.signal(Topic::Account(delivered.account));
                }
                LetterAnswer {
                    delivered_at: delivered.at,
                    new: delivered.new,
                    to: Some(stamped(recipient)),
                }
            })
        };
        let answer = answer.map_err(|e| match (e, limited) {
            (HubError::MailLimit(_) | HubError::RateLimited(_), Some(wait)) => {
                HubError::MailLimit(wait)
            }
            (HubError::RateLimited(wait), None) => HubError::MailLimit(wait),
            (e, _) => e,
        })?;
        if answer.new {
            if let Some(key) = person {
                network.remote_letters.count(key);
            }
            network.remote_library_letters.count(library);
        }
        tracing::debug!("letter of another hub delivered");
        Ok(json!(answer))
    }

    async fn take_withdrawal(&self, peer: i64, op: WithdrawOp) -> Result<Value, HubError> {
        let account = public_id(&op.account)?;
        let library = public_id(&op.library)?;
        let (days, now) = (self.config().lending.access_request_days, self.now());
        let withdrawn = self
            .db(move |conn| {
                mailbox::withdraw_remote(conn, (peer, &account), &library, &op.id, days, now)
            })
            .await?;
        if let Some(library) = withdrawn {
            self.0.held.signal(Topic::Requests(library));
        }
        Ok(json!(WithdrawAnswer {
            withdrawn: withdrawn.is_some()
        }))
    }

    async fn take_reply(&self, peer: i64, op: ReplyOp) -> Result<Value, HubError> {
        if !super::api::valid_record_id(&op.id) {
            return Err(HubError::BadRequest("invalid record id"));
        }
        let config = self.config();
        let max = config.lending.max_record_bytes as usize;
        let data = (op.data.as_deref())
            .map(|d| decode(d, max, "invalid record data"))
            .transpose()?;
        let (library, hash, now) = (public_id(&op.library)?, token_hash(&op.hash)?, self.now());
        let token = self
            .read(move |conn| mailbox::reply_token_of(conn, &hash, (peer, &library), now))
            .await?;
        (self.0.reply_writes.begin(hash, Instant::now())).map_err(HubError::RateLimited)?;
        let seq = self
            .db(move |conn| {
                if data.is_some() {
                    store::check_mail_pause(conn, now)?;
                }
                mailbox::reply_write(conn, &token, &op.id, data, &config, now)
            })
            .await?;
        if seq.is_some() {
            self.0.held.signal(Topic::Account(token.account));
        }
        Ok(json!(ReplyAnswer { seq }))
    }

    async fn take_tokens(&self, peer: i64, keep: bool, op: TokensOp) -> Result<Value, HubError> {
        if op.hashes.len() > super::api::MAX_SYNC_RECORDS {
            return Err(HubError::TooLarge);
        }
        let library = public_id(&op.library)?;
        let hashes: Vec<[u8; 32]> = (op.hashes.iter())
            .map(|h| token_hash(h))
            .collect::<Result<_, _>>()?;
        let (days, now) = (self.config().lending.grant_reply_days, self.now());
        let kept = self
            .db(move |conn| {
                let of = (peer, &library);
                if keep {
                    return mailbox::keep_tokens_of(conn, of, &hashes, days, now);
                }
                mailbox::release_tokens_of(conn, of, &hashes)?;
                Ok(Vec::new())
            })
            .await?;
        let tokens = (kept.iter())
            .map(|t| TokenAnswer {
                hash: text(&t.hash),
                expires_at: t.expires_at,
            })
            .collect();
        Ok(json!(KeepAnswer { tokens }))
    }
}

/// Refuses unless `library` may write to the person `id` of the hub `hub`: a reply to
/// their mailbox letter `in_reply_to`, or an automatic letter (`None`).
fn may_write(
    conn: &rusqlite::Connection,
    library: i64,
    (hub, id): (&str, &AccountId),
    in_reply_to: Option<&str>,
    now: i64,
) -> Result<(), HubError> {
    let to = match mailbox::party(conn, id, Some(hub)) {
        Err(HubError::NotFound) => return Err(HubError::NoReplyAllowance),
        to => to?,
    };
    let allowed = match in_reply_to {
        Some(record) => mail::may_reply(conn, library, to, record, now)?,
        None => mail::may_write_auto(conn, library, to, now)?,
    };
    allowed.then_some(()).ok_or(HubError::NoReplyAllowance)
}

/// A person of this hub as other hubs are told of them.
fn stamped(person: mail::Person) -> SenderStamp {
    SenderStamp {
        account: person.public_id.to_string(),
        library: person.library_public.to_string(),
        address: person.address,
    }
}

/// Who `sender` is: a person of the hub `hub` (its number and name), or a library
/// (`library`).
fn stamp_of(
    sender: &SenderStamp,
    (peer, hub): (i64, &str),
    library: bool,
) -> Result<Stamp, HubError> {
    let stamp = Stamp {
        peer,
        account: public_id(&sender.account)?,
        library: public_id(&sender.library)?,
        address: address_of(&sender.address, hub, library)?,
        mail: None,
    };
    if library && stamp.account != stamp.library {
        return Err(HubError::BadRequest("not a library's stamp"));
    }
    Ok(stamp)
}

/// `address` of a person (`name.handle`) or a library (`handle`) of the hub `hub`, if it is
/// written as this hub writes addresses.
fn address_of(address: &str, hub: &str, library: bool) -> Result<String, HubError> {
    let plain = match parse(&format!("{address}@{hub}"), Here { hub }) {
        Ok(Address::Person { name, handle, .. }) if !library => format!("{name}.{handle}"),
        Ok(Address::Library { handle, .. }) if library => handle,
        _ => return Err(HubError::BadRequest("not such an address")),
    };
    if plain != address {
        return Err(HubError::BadRequest("not such an address"));
    }
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamped_address_is_a_plain_persons() {
        let address_of = |address, hub| address_of(address, hub, false);
        assert_eq!(address_of("eve.far", "b.example").unwrap(), "eve.far");
        for bad in [
            "far",
            "Eve.far",
            "eve.far@c.example",
            "eve.far@b.example",
            "*.far",
            "eve.far ",
            "a.b.far",
            "",
        ] {
            assert!(address_of(bad, "b.example").is_err(), "{bad}");
        }
        let library = |address| super::address_of(address, "b.example", true);
        assert_eq!(library("far").unwrap(), "far");
        for bad in ["eve.far", "Far", "far@b.example", ""] {
            assert!(library(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_token_that_is_gone_is_a_401_for_the_library() {
        let status = |e| for_library(e).status_and_code();
        assert_eq!(status(HubError::TokenGone).0, 401);
        for e in [
            HubError::Suspended,
            HubError::RateLimited(std::time::Duration::ZERO),
            HubError::Unauthorized,
            HubError::Blocked,
        ] {
            assert_eq!(status(e).1, "peer_refused");
        }
        assert_eq!(status(HubError::PeerDenied).1, "hub_denied");
        assert_eq!(status(HubError::PeerUnreachable).1, "peer_unreachable");
        // Nothing about a letter is a word on the library's own token or standing.
        let letter = |e| for_letter(e).status_and_code().1;
        let hour = std::time::Duration::from_secs(3600);
        for e in [
            HubError::TokenGone,
            HubError::Unauthorized,
            HubError::Suspended,
            HubError::MailPaused(hour),
            HubError::MailLimit(hour),
            HubError::RateLimited(hour),
        ] {
            assert_eq!(letter(e), "peer_refused");
        }
        assert_eq!(letter(HubError::StaleKeys), "stale_keys");
        assert_eq!(letter(HubError::NoReplyAllowance), "no_reply_allowance");
        assert_eq!(letter(HubError::PeerUnreachable), "peer_unreachable");
    }
}
