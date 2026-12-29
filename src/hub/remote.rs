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
        let stamp = Stamp {
            peer,
            account: public_id(&op.sender.account)?,
            library: public_id(&op.sender.library)?,
            address: address_of(&op.sender.address, hub)?,
        };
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

/// `address` (`name.handle`) of a person of the hub `hub`, if it is written as this hub
/// writes addresses.
fn address_of(address: &str, hub: &str) -> Result<String, HubError> {
    match parse(&format!("{address}@{hub}"), Here { hub }) {
        Ok(Address::Person { name, handle, .. }) if format!("{name}.{handle}") == address => {
            Ok(address.to_owned())
        }
        _ => Err(HubError::BadRequest("not a person's address")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamped_address_is_a_plain_persons() {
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
    }
}
