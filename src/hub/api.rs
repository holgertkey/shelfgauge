//! The hub's JSON API under `/api/`.
//!
//! Binary values (device names, record data, login keys, salts, key bundles, invite
//! payloads) travel as unpadded base64url strings; blobs as raw request and response
//! bodies. `info` is open; creating a library, `prelogin`, `login`, the invite routes
//! and `pair` need no token and count against the per-address budget
//! ([`limit_public`]); every other route needs a token ([`require_token`]): a
//! library's or a device's, and says which it takes. A library's token acts for one of
//! its accounts in `sync` by naming it in the [`ACCOUNT_HEADER`]. Request bodies are
//! limited per route.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Extension, MatchedPath, Path, Query, Request, State};
use axum::handler::Handler;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::address::{account_key, normalize_label, parse_sign_in};
use super::config::{MIN_PASSWORD_ITERATIONS, MIN_PASSWORD_MEMORY_KIB, Registration};
use super::held::{Known, Topic, WAIT_MAX};
use super::limits::{LoginKey, client_key};
use super::mailbox::Party;
use super::mailbox::ReplyTo;
use super::operator::{self, OutwardEvent, RefusedBy};
use super::store::{
    self, Auth, DeviceAuth, DeviceInfo, Kdf, NewDevice, Password, RecordChange, Redeem, Role,
};
use super::{AccountId, HubError, HubState, Secret};
use crate::publication::format::{BlobPath, Envelope, PublicationId, SUPPORTED_VERSIONS};
use crate::web::security::peer_addr;
use crate::web::trace::HeldFor;
use shelfgauge_core::catalog::{self, CatalogPath, Scope, ScopedPath};

/// The body limit of the small JSON routes.
const JSON_BODY_LIMIT: usize = 64 * 1024;

/// The largest record ciphertext.
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// The most records in one push.
pub const MAX_SYNC_RECORDS: usize = 500;

/// The body limit of a push.
pub const SYNC_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// The header naming the account (its public id) a library's token syncs.
pub const ACCOUNT_HEADER: &str = "x-shelfgauge-account";

/// The default and the largest page of a pull.
const SYNC_PAGE: u32 = 500;
const SYNC_PAGE_MAX: u32 = 1000;

/// The largest encrypted device name.
const MAX_NAME_BYTES: usize = 1024;

/// The length of a login key.
const LOGIN_KEY_LEN: usize = 32;

/// The largest sealed key bundle.
const MAX_BUNDLE_BYTES: usize = 4096;

/// The largest sealed invite payload.
const MAX_PAYLOAD_BYTES: usize = 8192;

/// The largest catalog blob: an index or a chunk of about a thousand entries sealed
/// (a few hundred KB), a thumbnail (a few KB). Small, as catalog blobs are kept in the
/// hub's database, behind its one connection.
pub const MAX_CATALOG_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// The record kinds.
const KINDS: &[&str] = &[
    PERSONAL_KIND,
    DELIVERY_KIND,
    SHELF_RELEASE_KIND,
    "library_key",
    "profile",
    RECOVERY_CODE_KIND,
    store::REQUEST_KINDS[0],
    store::REQUEST_KINDS[1],
    INBOX_KIND,
    MAIL_KIND,
];

/// The kind of a letter delivered into an account (V3 Phase 53): written by the hub's
/// mail routes only, deleted by the account's devices once taken.
const MAIL_KIND: &str = super::mail::MAIL_KIND;

/// The kind of what a library writes into an account with a reply token (V3 Phase
/// 49): what it is (a grant, a receipt, …) is sealed inside.
const INBOX_KIND: &str = super::mailbox::INBOX_KIND;

/// The body limit of the mailbox and reply routes (a record of at most
/// `[lending] max_record_bytes`, at most 64 KiB, in base64url).
const MAILBOX_BODY_LIMIT: usize = 128 * 1024;

/// The largest body of `POST /api/mail/group` (V3 Phases 53.1 and 56.12): 63 copies of
/// the largest letter `[mail] max_letter_bytes` allows (65 536 sealed), in base64.
pub const GROUP_BODY_LIMIT: usize = 6 * 1024 * 1024;

/// The kind of a personal record (sealed under the person's personal key; its kind,
/// book and content are hidden from the hub and the library).
const PERSONAL_KIND: &str = shelfgauge_core::keys::PERSONAL_KIND;

/// The kind of a book the library put on a member's shelf (under the account key).
const DELIVERY_KIND: &str = "delivery";

/// The kind a member's device writes when the person takes a delivered book off the
/// shelf (under the account key): the library takes the book down.
const SHELF_RELEASE_KIND: &str = "shelf_release";

/// The kind under which a device keeps its recovery code for its library, if the
/// person trusts the code to it (under the account key).
const RECOVERY_CODE_KIND: &str = "recovery_code";

/// Whether a change of a record of `kind` may be made by the library's token
/// (`by_library`) or a device of the account; `owner` tells that the account is the
/// library's own, `delete` that the change deletes the record.
///
/// Personal records are written by the person's devices only: for the owner the
/// library's computer is one of them (V3 S6), for a member never (its one way in is
/// the restore of a backup, a separate route). Deliveries and library keys are the
/// library's, a release and the profile the devices'; the library deletes a release
/// it handled. Requests are written by both (a refusal is the library's). `inbox`
/// records come through a reply token, `mail` records through the mail routes; a
/// device only deletes them.
fn may_write(kind: &str, by_library: bool, owner: bool, delete: bool) -> bool {
    match kind {
        PERSONAL_KIND => !by_library || owner,
        SHELF_RELEASE_KIND => !by_library || delete,
        DELIVERY_KIND | "library_key" => by_library,
        // The recovery code a person trusts to their library (V3 Phase 43): written by
        // the devices, read by the library.
        "profile" | RECOVERY_CODE_KIND => !by_library,
        // Written through a reply token only; the account's devices delete them once
        // moved into personal records.
        INBOX_KIND | MAIL_KIND => !by_library && delete,
        _ => store::REQUEST_KINDS.contains(&kind),
    }
}

/// The API routes.
pub(super) fn routes(state: &HubState) -> Router<HubState> {
    let token = || from_fn_with_state(state.clone(), require_token);
    let public = || from_fn_with_state(state.clone(), limit_public);
    let small = || DefaultBodyLimit::max(JSON_BODY_LIMIT);
    let blob_limit = usize::try_from(state.config().limits.max_blob_bytes).unwrap_or(usize::MAX);

    let open = Router::new().route(&state.path("/api/info"), get(info));
    let hubs = Router::new()
        .route(
            &state.path(super::network::FORWARD_PATH),
            post(super::network::receive),
        )
        .layer(from_fn_with_state(state.clone(), name_client))
        .layer(DefaultBodyLimit::max(super::network::FORWARD_BODY_LIMIT));
    let unauthenticated = Router::new()
        .route(&state.path("/api/libraries"), post(create_library))
        .route(
            &state.path("/api/libraries/challenge"),
            get(registration_challenge),
        )
        .route(&state.path("/api/prelogin"), post(prelogin))
        .route(&state.path("/api/login"), post(login))
        .route(&state.path("/api/invites/preview"), post(preview_invite))
        .route(&state.path("/api/invites/redeem"), post(redeem_invite))
        .route(&state.path("/api/pair"), post(pair))
        .route(&state.path("/api/recover/open"), post(recover_open))
        .route(&state.path("/api/recover"), post(recover))
        .route(
            &state.path("/api/library-recovery/start"),
            post(library_recovery_start),
        )
        .route(
            &state.path("/api/library-recovery/finish"),
            post(library_recovery_finish),
        )
        .layer(small())
        .route_layer(public());
    let mailbox_limit = || DefaultBodyLimit::max(MAILBOX_BODY_LIMIT);
    let reply = Router::new()
        .route(&state.path("/api/reply"), post(reply_write))
        .route(&state.path("/api/reply/delete"), post(reply_delete))
        .layer(mailbox_limit());
    let read = Router::new()
        .route(&state.path("/api/audience/{*path}"), get(audience_read))
        .route(&state.path("/api/lent/{id}/{*blob}"), get(shared_read))
        .layer(from_fn_with_state(state.clone(), let_other_hubs_read));
    let authenticated = Router::new()
        .route(
            &state.path("/api/mailbox"),
            post(mailbox_write.layer(mailbox_limit())),
        )
        .route(&state.path("/api/mailbox/withdraw"), post(mailbox_withdraw))
        .route(&state.path("/api/tokens/revoke"), post(revoke_reply_token))
        .route(&state.path("/api/library/mailbox"), get(mailbox_pull))
        .route(
            &state.path("/api/library/mailbox/delete"),
            post(mailbox_delete),
        )
        .route(&state.path("/api/library/read-tokens"), get(read_tokens))
        .route(
            &state.path("/api/library/read-tokens/{hash}"),
            put(add_read_token).delete(delete_read_token),
        )
        .route(&state.path("/api/library/reply-tokens"), get(reply_tokens))
        .route(
            &state.path("/api/library/reply-tokens/keep"),
            post(keep_reply_tokens),
        )
        .route(
            &state.path("/api/library/reply-tokens/release"),
            post(release_reply_tokens),
        )
        .route(&state.path("/api/library/blocks"), get(blocks))
        .route(
            &state.path("/api/library/blocks/{account}"),
            put(block).delete(unblock),
        )
        .route(&state.path("/api/account"), get(account).delete(leave))
        .route(&state.path("/api/bundle"), get(bundle))
        .route(&state.path("/api/password"), post(change_password))
        .route(
            &state.path("/api/password/after-reset"),
            post(password_after_reset),
        )
        .route(&state.path("/api/password/first"), put(first_password))
        .route(&state.path("/api/recovery"), put(set_recovery))
        .route(&state.path("/api/name"), post(change_name))
        .route(&state.path("/api/devices"), get(devices))
        .route(&state.path("/api/devices/{id}"), delete(remove_device))
        .route(&state.path("/api/devices/{id}/name"), put(rename_device))
        .route(&state.path("/api/library"), delete(delete_library))
        .route(&state.path("/api/library/handle"), post(change_handle))
        .route(
            &state.path("/api/library/keys"),
            get(get_library_keys).put(put_library_keys),
        )
        .route(&state.path("/api/library/card"), put(put_library_card))
        .route(
            &state.path("/api/library/vault"),
            get(get_vault).put(put_vault.layer(DefaultBodyLimit::max(SYNC_BODY_LIMIT))),
        )
        .route(
            &state.path("/api/library/recovery"),
            delete(cancel_library_recovery),
        )
        .route(&state.path("/api/lookup"), post(lookup))
        .route(&state.path("/api/library/lookup"), post(lookup_by_library))
        .route(&state.path("/api/mail"), post(mail_write))
        .route(&state.path("/api/mail/key"), put(put_mail_key))
        .route(
            &state.path("/api/mail/group"),
            post(mail_group.layer(DefaultBodyLimit::max(GROUP_BODY_LIMIT))),
        )
        .route(&state.path("/api/mail/pass"), post(mail_pass))
        .route(&state.path("/api/mail/pass/revoke"), post(mail_pass_revoke))
        .route(
            &state.path("/api/mail/settings"),
            get(mail_settings).put(set_mail_settings),
        )
        .route(&state.path("/api/mail/allow"), post(mail_allow))
        .route(&state.path("/api/mail/disallow"), post(mail_disallow))
        .route(&state.path("/api/mail/block"), post(mail_block))
        .route(&state.path("/api/mail/unblock"), post(mail_unblock))
        .route(&state.path("/api/library/mail"), post(library_mail_reply))
        .route(
            &state.path("/api/library/mail/auto"),
            post(library_mail_auto),
        )
        .route(
            &state.path("/api/library/mail/key/{account}"),
            get(library_mail_key),
        )
        .route(&state.path("/api/library/accounts"), get(members))
        .route(
            &state.path("/api/library/accounts/{id}"),
            delete(delete_member),
        )
        .route(
            &state.path("/api/library/accounts/{id}/keep"),
            post(keep_member),
        )
        .route(
            &state.path("/api/library/accounts/{id}/devices"),
            delete(sign_out_member),
        )
        .route(
            &state.path("/api/library/accounts/{id}/restore"),
            post(restore_member),
        )
        .route(&state.path("/api/library/invites"), post(create_invite))
        .route(
            &state.path("/api/library/invites/{id}"),
            delete(withdraw_invite),
        )
        .route(
            &state.path("/api/library/owner/password"),
            put(set_owner_password),
        )
        .route(&state.path("/api/library/owner/name"), post(set_owner_name))
        .route(
            &state.path("/api/library/owner/release"),
            post(release_owner),
        )
        .route(
            &state.path("/api/library/owner/devices"),
            get(owner_devices),
        )
        .route(
            &state.path("/api/library/owner/devices/{id}"),
            delete(remove_owner_device),
        )
        .route(&state.path("/api/pairings"), post(create_pairing))
        .route(&state.path("/api/pub"), get(publications))
        .route(&state.path("/api/pub/{id}"), delete(delete_publication))
        .route(
            &state.path("/api/pub/{id}/{*blob}"),
            get(get_blob).put(put_blob.layer(DefaultBodyLimit::max(blob_limit))),
        )
        .route(&state.path("/api/library/pending"), get(pending))
        .route(&state.path("/api/library/state"), get(library_state))
        .route(&state.path("/api/catalog"), get(catalog_list))
        .route(
            &state.path("/api/catalog/{*path}"),
            get(get_catalog_blob)
                .put(put_catalog_blob.layer(DefaultBodyLimit::max(MAX_CATALOG_BLOB_BYTES)))
                .delete(delete_catalog_blob),
        )
        .route(
            &state.path("/api/sync"),
            get(pull).post(push.layer(DefaultBodyLimit::max(SYNC_BODY_LIMIT))),
        )
        .layer(small())
        .route_layer(token());
    open.merge(unauthenticated)
        .merge(authenticated)
        .merge(hubs)
        .merge(reply)
        .merge(read)
}

/// Middleware: the library or device token of `Authorization: Bearer`; records
/// `library` (and a device's `account`) on the request span and takes one request
/// from the token's rate limit.
async fn require_token(State(state): State<HubState>, mut req: Request, next: Next) -> Response {
    let Some(token) = bearer(req.headers()) else {
        return HubError::Unauthorized.into_response();
    };
    let now = state.now();
    let found = state
        .read(move |conn| store::authenticate_seen(conn, &token, now))
        .await;
    let (auth, read_only, deleting) = match found {
        Ok((Some(found), seen)) => {
            state.hub().note_seen(seen);
            (found.auth, found.read_only, found.deleting)
        }
        Ok((None, _)) => return HubError::Unauthorized.into_response(),
        Err(e) => return e.into_response(),
    };
    let span = tracing::Span::current();
    span.record("library", auth.library());
    if let Auth::Device(device) = auth {
        span.record("account", device.account);
    }
    if let Err(wait) = state.0.devices.take(bucket(&auth), Instant::now()) {
        tracing::debug!("rate limited a token");
        let refused = HubError::RateLimited(wait).into_response();
        return operator::refused_for(refused, auth.library(), refused_by(&auth));
    }
    if read_only && !allowed_read_only(&state, &req) {
        tracing::debug!("refused a change of a suspended library or account");
        return HubError::Suspended.into_response();
    }
    // An account the admin deleted is read only until it goes, but may still leave.
    let leaving = req.method() == Method::DELETE
        && req
            .extensions()
            .get::<MatchedPath>()
            .is_some_and(|p| p.as_str() == state.path("/api/account"));
    if deleting && !allowed_read_only(&state, &req) && !leaving {
        tracing::debug!("refused a change of an account being deleted");
        return HubError::Deleting.into_response();
    }
    // Load shedding (Phase A): a device's reads but a sync wait; writes, syncs and
    // the library's own requests never do.
    if let Auth::Device(_) = auth
        && req.method() == Method::GET
        && !(req.extensions().get::<MatchedPath>())
            .is_some_and(|p| p.as_str() == state.path("/api/sync"))
        && let Err(busy) = state.shed()
    {
        return busy.into_response();
    }
    req.extensions_mut().insert(auth);
    operator::refused_for(next.run(req).await, auth.library(), refused_by(&auth))
}

/// Who of its library a token's refused request is counted for: a device is one of
/// its people (the operator's count only), the library's token the library.
fn refused_by(auth: &Auth) -> RefusedBy {
    match auth {
        Auth::Device(_) => RefusedBy::Member,
        Auth::Library(_) => RefusedBy::Library,
    }
}

/// The changes a suspended library or account may still make (V3 concept 3.6: read,
/// sign in, export): look after its devices and passwords, and sign a member's devices
/// out. Every other request that is not a `GET` is refused.
const READ_ONLY_CHANGES: &[(Method, &str)] = &[
    (Method::POST, "/api/password"),
    (Method::POST, "/api/password/after-reset"),
    (Method::PUT, "/api/password/first"),
    (Method::POST, "/api/library/owner/release"),
    (Method::PUT, "/api/recovery"),
    (Method::DELETE, "/api/devices/{id}"),
    (Method::PUT, "/api/devices/{id}/name"),
    (Method::PUT, "/api/library/owner/password"),
    (Method::DELETE, "/api/library/owner/devices/{id}"),
    (Method::DELETE, "/api/library/accounts/{id}/devices"),
    // Taking back what one gave another library (V3 Phase 49).
    (Method::POST, "/api/mailbox/withdraw"),
    (Method::POST, "/api/tokens/revoke"),
    // Leaving a group conversation (V3 Phase 53.1).
    (Method::POST, "/api/mail/pass/revoke"),
    // The library's recovery code (V3 Phase 48.1): keeping it current and refusing a
    // restore someone else started.
    (Method::PUT, "/api/library/vault"),
    (Method::DELETE, "/api/library/recovery"),
];

/// Whether `req` may be made by a suspended library or account.
fn allowed_read_only(state: &HubState, req: &Request) -> bool {
    let method = req.method();
    if method == Method::GET || method == Method::HEAD {
        return true;
    }
    let Some(path) = req.extensions().get::<MatchedPath>() else {
        return false;
    };
    (READ_ONLY_CHANGES.iter()).any(|(m, p)| m == method && path.as_str() == state.path(p))
}

/// The rate-limit bucket of a token, also the key of its held calls: device ids are
/// positive, a library's token takes the negative of its id.
fn bucket(auth: &Auth) -> i64 {
    match auth {
        Auth::Device(device) => device.device,
        Auth::Library(library) => -library,
    }
}

/// The seconds a call asks to be held (`wait`), at most [`WAIT_MAX`].
fn held_secs(wait: Option<u32>) -> u32 {
    wait.unwrap_or(0).min(WAIT_MAX)
}

/// `response` marked as held for `held` (not logged as a slow request).
fn held_response(body: serde_json::Value, held: Duration) -> Response {
    let mut response = Json(body).into_response();
    response.extensions_mut().insert(HeldFor(held));
    response
}

/// The device of a request that only a signed-in device may make.
fn device_only(auth: Auth) -> Result<DeviceAuth, HubError> {
    match auth {
        Auth::Device(device) => Ok(device),
        Auth::Library(_) => Err(HubError::Forbidden("only a signed-in device may do this")),
    }
}

/// The library of a request that only its own token may make.
fn library_only(auth: Auth) -> Result<i64, HubError> {
    match auth {
        Auth::Library(library) => Ok(library),
        Auth::Device(_) => Err(HubError::Forbidden("only the library may do this")),
    }
}

/// The `X-Forwarded-For` header name.
const X_FORWARDED_FOR: &str = "x-forwarded-for";

/// Middleware: the per-address budget of the routes without a token, keyed by
/// [`client_key`] (never logged).
async fn limit_public(State(state): State<HubState>, mut req: Request, next: Next) -> Response {
    let address = client_of(&state, &req);
    if let Err(wait) = state.0.public.begin(address, Instant::now()) {
        tracing::debug!("rate limited a request without a token");
        return HubError::RateLimited(wait).into_response();
    }
    req.extensions_mut().insert(ClientKey(address));
    next.run(req).await
}

/// Middleware: only the [`ClientKey`], for the calls between hubs, which have limits of
/// their own ([`super::network`]).
async fn name_client(State(state): State<HubState>, mut req: Request, next: Next) -> Response {
    let address = client_of(&state, &req);
    req.extensions_mut().insert(ClientKey(address));
    next.run(req).await
}

/// The key of the client of `req` for the per-address limits.
fn client_of(state: &HubState, req: &Request) -> Option<std::net::IpAddr> {
    let forwarded: Option<Vec<&str>> = (req.headers().get_all(X_FORWARDED_FOR).iter())
        .map(|value| value.to_str().ok())
        .collect();
    client_key(
        peer_addr(req).map(|a| a.ip()),
        forwarded.as_deref(),
        &state.0.trusted_proxies,
    )
}

/// The key of the request's client for the per-address limits (set by
/// [`limit_public`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct ClientKey(pub(super) Option<std::net::IpAddr>);

/// The token of an `Authorization: Bearer <token>` header.
fn bearer(headers: &HeaderMap) -> Option<Secret> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && token.len() <= 256)
        .then(|| Secret::from_text(token))
}

/// The body of a JSON route, or the error to answer (never echoing the body).
fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, HubError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(HubError::TooLarge)
        }
        Err(_) => Err(HubError::BadRequest("invalid JSON body")),
    }
}

/// An optional JSON body: `None` when the body is empty.
fn optional_json<T: DeserializeOwned>(
    body: Result<Bytes, BytesRejection>,
) -> Result<Option<T>, HubError> {
    let body = match body {
        Ok(body) => body,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(HubError::TooLarge);
        }
        Err(_) => return Err(HubError::BadRequest("cannot read the body")),
    };
    if body.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| HubError::BadRequest("invalid JSON body"))
}

/// Decodes an unpadded base64url field of at most `max` bytes.
pub(super) fn decode(value: &str, max: usize, what: &'static str) -> Result<Vec<u8>, HubError> {
    // Four characters per three bytes: reject long text before decoding it.
    if value.len() > max.div_ceil(3) * 4 {
        return Err(HubError::TooLarge);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| HubError::BadRequest(what))?;
    if bytes.len() > max {
        return Err(HubError::TooLarge);
    }
    Ok(bytes)
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A device name field (encrypted by the client), if any.
fn device_name(name: Option<&str>) -> Result<Option<Vec<u8>>, HubError> {
    name.map(|n| decode(n, MAX_NAME_BYTES, "invalid device name"))
        .transpose()
}

/// A login key field (exactly [`LOGIN_KEY_LEN`] bytes).
fn login_key(value: &str) -> Result<Vec<u8>, HubError> {
    let key = decode(value, LOGIN_KEY_LEN, "invalid login key")?;
    if key.len() != LOGIN_KEY_LEN {
        return Err(HubError::BadRequest("invalid login key"));
    }
    Ok(key)
}

/// A name or handle field in its stored form.
fn label(value: &str, what: &'static str) -> Result<String, HubError> {
    normalize_label(value).ok_or(HubError::BadRequest(what))
}

/// A public id from the path or a body; malformed ones are "not found".
fn public_id(id: &str) -> Result<AccountId, HubError> {
    id.parse().map_err(|_| HubError::NotFound)
}

/// A device list as the API sends it; `current` marks the calling device.
pub(super) fn device_list(devices: &[DeviceInfo], current: Option<i64>) -> serde_json::Value {
    let list: Vec<_> = devices
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name.as_deref().map(encode),
                "created_at": d.created_at,
                "last_seen_at": d.last_seen_at,
                "current": Some(d.id) == current,
            })
        })
        .collect();
    serde_json::Value::Array(list)
}

/// The answer to a new device token.
fn issued(device: NewDevice) -> Response {
    (StatusCode::CREATED, Json(issued_json(&device))).into_response()
}

fn issued_json(device: &NewDevice) -> serde_json::Value {
    json!({
        "library": device.library_id.to_string(),
        "account": device.account_id.to_string(),
        "device": device.device,
        "token": device.token.as_str(),
    })
}

/// `GET /api/info`: what this hub supports and allows, and whether it accepts new
/// data (`accepting`: below `max_total_bytes`).
async fn info(State(state): State<HubState>) -> Result<Json<serde_json::Value>, HubError> {
    let accepting = state.accepting().await?;
    let notice = (state.hub_notice().await?).map(|(text, at)| json!({ "text": text, "at": at }));
    let config = state.config();
    let library_limits =
        |new| store::LibraryLimits::of(&store::LibraryQuotas::default(), &config, new);
    let new_library_limits = (config.libraries.probation_days > 0).then(|| library_limits(true));
    Ok(Json(json!({
        "service": "shelfgauge-hub",
        "version": crate::VERSION,
        "protocol": super::PROTOCOLS,
        "network": super::network::info(&state).await?,
        "formats": SUPPORTED_VERSIONS,
        "catalog_formats": catalog::CATALOG_SUPPORTED_VERSIONS,
        "registration": config.libraries.registration.as_str(),
        "accepting": accepting,
        "wait_max": WAIT_MAX,
        "notice": notice,
        "operator": {
            "name": config.operator.name,
            "contact": config.operator.contact,
            "terms": state.hub().terms().is_some(),
            "terms_version": config.operator.terms_version,
        },
        "passwords": {
            "algorithm": "argon2id",
            "memory_kib": config.passwords.memory_kib,
            "iterations": config.passwords.iterations,
            "parallelism": 1,
        },
        "limits": {
            "max_blob_bytes": config.limits.max_blob_bytes,
            "max_catalog_blob_bytes": MAX_CATALOG_BLOB_BYTES,
            "max_record_bytes": MAX_RECORD_BYTES,
            "max_sync_records": MAX_SYNC_RECORDS,
            "max_sync_body_bytes": SYNC_BODY_LIMIT,
            "publication_expiry_days": config.limits.publication_expiry_days,
            "pairing_ttl_secs": store::PAIRING_TTL,
            "max_library_accounts": config.libraries.max_members,
            "member_invite_max_days": config.libraries.member_invite_max_days,
            "expiry_days": config.libraries.expiry_days,
            "expiry_warning_days": config.libraries.expiry_warning_days,
            "deletion_delay_days": config.libraries.deletion_delay_days,
            "probation_days": config.libraries.probation_days,
            "unused_library_days": config.libraries.unused_library_days,
            "established_active_days": config.libraries.established_active_days,
            "name_reuse_days": config.libraries.name_reuse_days,
        },
        // What a library may do here, and what in its first `probation_days` (null: the
        // hub has no probation).
        "library_limits": library_limits(false),
        "new_library_limits": new_library_limits,
        "lending": {
            "access_request_days": config.lending.access_request_days,
            "max_record_bytes": config.lending.max_record_bytes,
            "outsiders": config.lending.outsiders,
            "book_requests_per_day": config.lending.book_requests_per_day,
            "book_request_days": config.lending.book_request_days,
            "max_lent_copy_days": config.lending.max_lent_copy_days,
            "max_grants": config.lending.max_grants,
        },
        "mail": {
            "max_letter_bytes": config.mail.max_letter_bytes,
            "letters_per_day": config.mail.letters_per_day,
            "new_correspondents_per_day": config.mail.new_correspondents_per_day,
            "library_reply_days": config.mail.library_reply_days,
            "max_allowed": config.mail.max_allowed,
            "max_blocks": config.mail.max_blocks,
            "group_members": config.mail.group_members,
            "groups_per_account": config.mail.groups_per_account,
        },
        "quotas": {
            "max_bytes": config.quotas.max_bytes,
            "max_publications": config.quotas.max_publications,
            "max_devices": config.quotas.max_devices,
        },
    })))
}

/// `GET /api/library/state` (the library's token only): whether the operator
/// suspended it, its standing (probation, first use, days online, whether its handle is
/// fixed), its held names, what it may do now and after probation, what it stores, the operator's notices about it and its accounts (oldest first, the
/// newest 50) with the reasons, and its own outward counters of today (`today`, [`operator::LibraryDay::library_own`]: never
/// its people's requests or refusals; at most a minute old).
async fn library_state(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let config = state.config();
    let libraries = config.libraries.clone();
    let now = state.now();
    let (suspended, usage, own_quotas, notices, standing, today, held) = state
        .read(move |conn| {
            Ok((
                store::library_suspended(conn, library)?,
                (
                    store::library_bytes(conn, library)?,
                    store::library_publications(conn, library)?,
                    store::library_accounts(conn, library)?,
                ),
                store::library_quotas(conn, library)?.unwrap_or_default(),
                operator::notices(conn, library)?,
                store::standing(conn, library, &libraries)?.ok_or(HubError::NotFound)?,
                operator::library_day(conn, library, now)?,
                store::held_names(conn, library)?,
            ))
        })
        .await?;
    let in_probation = standing.in_probation(now);
    let limits = store::LibraryLimits::of(&own_quotas, &config, in_probation);
    let limits_after = in_probation.then(|| store::LibraryLimits::of(&own_quotas, &config, false));
    let notices: Vec<_> = (notices.iter())
        .map(|n| {
            json!({
                "id": n.id,
                "at": n.at,
                "kind": n.kind,
                "account": n.account.map(|a| a.to_string()),
                "detail": n.detail,
                "reason": n.reason,
            })
        })
        .collect();
    let name_days = config.libraries.name_reuse_days;
    let held_names: Vec<_> = (held.into_iter())
        .map(|h| json!({ "name": h.name, "until": expires_at(h.held_at, name_days) }))
        .collect();
    Ok(Json(json!({
        "suspended": suspended,
        "probation_until": in_probation.then_some(standing.probation_end),
        "unused_delete_at": standing.unused_delete_at(config.libraries.unused_library_days),
        "first_used": standing.first_used_at.is_some(),
        "handle_held": standing.handle_fixed(),
        "established": standing.established_at.is_some(),
        // The names of deleted members, and until when nobody gets them (null: never).
        "held_names": held_names,
        "active_days": standing.active_days,
        "established_active_days": config.libraries.established_active_days,
        // What it may do now, and once its probation is over (null outside it).
        "limits": limits,
        "limits_after": limits_after,
        // `invites_per_day` and `quotas` repeat `limits` for older libraries.
        "invites_per_day": limits.invites_per_day,
        "usage": {
            "bytes": usage.0,
            "publications": usage.1,
            "accounts": usage.2,
        },
        "quotas": {
            "max_bytes": limits.max_bytes,
            "max_publications": limits.max_publications,
            "max_accounts": limits.max_accounts,
        },
        "notices": notices,
        // The library's own counts: nothing of what its people did (V3 Phase 56).
        "today": today.library_own(),
    })))
}

/// The body of `POST /api/libraries`: the proof of work's `challenge` (base64url, as
/// [`registration_challenge`] gave it) with its `nonces`, when the hub asks for one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewLibraryBody {
    invite: Option<String>,
    handle: String,
    /// The first account's name (required unless `first_device` is `false`).
    owner_name: Option<String>,
    /// Sent by a library of 0.28 and later (V3 Phase 53.4): `true` makes the first
    /// account an ordinary member account with a device for the library's computer,
    /// `false` makes none. Absent (0.27 and before): an owner account.
    first_device: Option<bool>,
    challenge: Option<String>,
    nonces: Option<Vec<u64>>,
}

/// `GET /api/libraries/challenge`: a proof-of-work challenge for a new library
/// (`challenge` null when the hub asks for none), its `bits` per puzzle, the number of
/// `puzzles` and when it expires; refused while registration is closed
/// (`registration_closed`) or pauses (`registration_paused`, `503` with
/// `Retry-After`).
async fn registration_challenge(
    State(state): State<HubState>,
) -> Result<Json<serde_json::Value>, HubError> {
    state.shed()?;
    let config = state.config().libraries.clone();
    let now = state.now();
    let issued = state
        .read(move |conn| store::registration_challenge(conn, &config, now))
        .await?;
    let (challenge, bits) = match issued {
        Some((challenge, bits)) => (Some(encode(&challenge)), bits),
        None => (None, 0),
    };
    Ok(Json(json!({
        "challenge": challenge,
        "bits": bits,
        "puzzles": shelfgauge_core::pow::PUZZLES,
        "expires_at": now + super::registration::CHALLENGE_TTL,
    })))
}

/// `POST /api/libraries`: a new library with its token and its owner account.
async fn create_library(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<NewLibraryBody>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let handle = label(&body.handle, "invalid handle")?;
    let owner_name = match (&body.owner_name, body.first_device) {
        (_, Some(false)) => None,
        (Some(name), _) => Some(label(name, "invalid name")?),
        (None, _) => return Err(HubError::BadRequest("invalid name")),
    };
    let first_device = body.first_device;
    // Invite codes are their own limit; only open registration counts addresses.
    let open = state.config().libraries.registration == Registration::Open;
    if open {
        state
            .0
            .new_libraries
            .check(client, Instant::now())
            .map_err(HubError::LibraryLimit)?;
    }
    let invite = body.invite.as_deref().map(Secret::from_text);
    let challenge = match body.challenge.as_deref() {
        Some(text) => Some(decode(
            text,
            super::registration::CHALLENGE_LEN,
            "invalid challenge",
        )?),
        None => None,
    };
    let nonces = body.nonces.unwrap_or_default();
    let config = state.config().libraries.clone();
    let now = state.now();
    let library = state
        .db(move |conn| {
            let registrant = store::Registrant {
                invite: invite.as_ref(),
                client,
                proof: challenge.as_deref().map(|c| (c, nonces.as_slice())),
            };
            let first = match (first_device, owner_name.as_deref()) {
                (Some(true), Some(name)) => store::FirstAccount::Member(name),
                (None, Some(name)) => store::FirstAccount::Owner(name),
                _ => store::FirstAccount::None,
            };
            store::create_library(conn, &config, registrant, &handle, first, now)
        })
        .await?;
    if open {
        state.0.new_libraries.count(client);
    }
    let span = tracing::Span::current();
    span.record("library", library.library);
    if let Some(account) = library.owner {
        span.record("account", account);
    }
    tracing::info!(library = library.library, "library created");
    let unused_days = state.config().libraries.unused_library_days;
    let body = json!({
        "library": library.library_id.to_string(),
        "token": library.token.as_str(),
        "owner": library.owner_id.map(|id| id.to_string()),
        "device": library.device.as_ref().map(issued_json),
        "unused_delete_at": (unused_days > 0).then(|| now + i64::from(unused_days) * store::DAY),
    });
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// The body of `POST /api/prelogin`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreloginBody {
    address: String,
}

fn kdf_json(kdf: Kdf) -> serde_json::Value {
    json!({
        "algorithm": "argon2id",
        "memory_kib": kdf.memory_kib,
        "iterations": kdf.iterations,
        "parallelism": 1,
    })
}

/// `POST /api/prelogin`: the salt and Argon2id parameters of an address (a stable
/// fake salt for an unknown one).
async fn prelogin(
    State(state): State<HubState>,
    body: Result<Json<PreloginBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let (name, handle) = parse_sign_in(&body.address)
        .ok_or(HubError::BadRequest("invalid address (name.library)"))?;
    let defaults = state.config().passwords.clone();
    let prelogin = state
        .db(move |conn| store::prelogin(conn, &name, &handle, &defaults))
        .await?;
    Ok(Json(json!({
        "salt": encode(&prelogin.salt),
        "kdf": kdf_json(prelogin.kdf),
    })))
}

/// The body of `POST /api/login`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginBody {
    address: String,
    login_key: String,
    device_name: Option<String>,
    remove_device: Option<i64>,
}

/// The [`LoginKey`] of an address.
fn address_key(name: &str, handle: &str) -> LoginKey {
    LoginKey::Address(Sha256::digest(account_key(name, handle).as_bytes()).into())
}

/// `POST /api/login`: signs in with the login key and adds this browser as a device;
/// at the device limit `409 device_limit` lists the devices, and the same request with
/// `remove_device` removes one first. Failures slow the address and the client down.
async fn login(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<LoginBody>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let (name, handle) = parse_sign_in(&body.address)
        .ok_or(HubError::BadRequest("invalid address (name.library)"))?;
    let key = login_key(&body.login_key)?;
    let device_name = device_name(body.device_name.as_deref())?;
    let mut keys = vec![address_key(&name, &handle)];
    keys.extend(client.map(LoginKey::Client));
    let now = state.now();
    state
        .0
        .logins
        .check(&keys, now)
        .map_err(HubError::RateLimited)?;
    let max_devices = state.config().quotas.max_devices;
    let remove = body.remove_device;
    let result = state
        .db(move |conn| {
            store::login(
                conn,
                &name,
                &handle,
                &key,
                device_name.as_deref(),
                remove,
                max_devices,
                now,
            )
        })
        .await;
    let device = match result {
        Ok(device) => device,
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!("failed sign-in");
            return Err(HubError::InvalidLogin);
        }
        Err(e) => return Err(e),
    };
    state.0.logins.succeed(keys[0]);
    let span = tracing::Span::current();
    span.record("library", device.library);
    span.record("account", device.account);
    tracing::info!(
        account = device.account,
        device = device.device,
        "signed in"
    );
    Ok(issued(device))
}

/// A password as a client sends it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordBody {
    login_key: String,
    salt: String,
    kdf: KdfBody,
    bundle: String,
    /// The personal key generations the bundle holds (none before V3 Phase 43).
    #[serde(default)]
    generations: Vec<u32>,
}

/// Argon2id parameters as a client sends them.
#[derive(Debug, Deserialize)]
struct KdfBody {
    memory_kib: u32,
    iterations: u32,
}

impl PasswordBody {
    /// The password to store; parameters below the built-in minimum are refused.
    fn parse(&self) -> Result<Password, HubError> {
        let key = login_key(&self.login_key)?;
        let salt = decode(&self.salt, store::SALT_LEN, "invalid salt")?;
        if salt.len() != store::SALT_LEN {
            return Err(HubError::BadRequest("invalid salt"));
        }
        if self.kdf.memory_kib < MIN_PASSWORD_MEMORY_KIB
            || self.kdf.iterations < MIN_PASSWORD_ITERATIONS
        {
            return Err(HubError::BadRequest("the password parameters are too weak"));
        }
        let bundle = decode(&self.bundle, MAX_BUNDLE_BYTES, "invalid bundle")?;
        if bundle.is_empty() {
            return Err(HubError::BadRequest("invalid bundle"));
        }
        Ok(Password {
            login_hash: store::login_hash(&key),
            salt,
            kdf: Kdf {
                memory_kib: self.kdf.memory_kib,
                iterations: self.kdf.iterations,
            },
            bundle,
            generations: generations(&self.generations)?,
        })
    }
}

/// A list of personal key generations as a client sends it: at most
/// [`store::MAX_GENERATIONS`], each from 1, sorted, no one twice.
fn generations(list: &[u32]) -> Result<Vec<u32>, HubError> {
    if list.len() > store::MAX_GENERATIONS || list.contains(&0) {
        return Err(HubError::BadRequest("invalid generations"));
    }
    let mut list = list.to_vec();
    list.sort_unstable();
    list.dedup();
    Ok(list)
}

/// The body of `POST /api/invites/preview`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteSecret {
    secret: String,
}

/// `POST /api/invites/preview`: what a member invite is for, without spending it.
async fn preview_invite(
    State(state): State<HubState>,
    body: Result<Json<InviteSecret>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let secret = Secret::from_text(&body.secret);
    let now = state.now();
    let preview = state
        .db(move |conn| store::preview_invite(conn, &secret, now))
        .await?;
    Ok(Json(json!({
        "kind": if preview.name.is_some() { "reset" } else { "new" },
        "handle": preview.handle,
        "name": preview.name,
        "payload": encode(&preview.payload),
        "expires_at": preview.expires_at,
    })))
}

/// The body of `POST /api/invites/redeem`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RedeemBody {
    secret: String,
    name: Option<String>,
    password: PasswordBody,
    device_name: Option<String>,
    remove_device: Option<i64>,
}

/// `POST /api/invites/redeem`: spends a member invite: a new account (`409
/// name_taken` leaves the invite unspent) or a new password of the account it resets,
/// and this browser as its device.
async fn redeem_invite(
    State(state): State<HubState>,
    body: Result<Json<RedeemBody>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let secret = Secret::from_text(&body.secret);
    let name = body
        .name
        .as_deref()
        .map(|n| label(n, "invalid name"))
        .transpose()?;
    let password = body.password.parse()?;
    let device_name = device_name(body.device_name.as_deref())?;
    let remove = body.remove_device;
    let max_devices = state.config().quotas.max_devices;
    let now = state.now();
    let device = state
        .db(move |conn| {
            let redeem = Redeem {
                name: name.as_deref(),
                password: &password,
                device_name: device_name.as_deref(),
                remove_device: remove,
            };
            store::redeem_invite(conn, &secret, &redeem, max_devices, now)
        })
        .await?;
    let span = tracing::Span::current();
    span.record("library", device.library);
    span.record("account", device.account);
    tracing::info!(
        account = device.account,
        device = device.device,
        "invite redeemed"
    );
    Ok(issued(device))
}

/// The body of `POST /api/pair`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairRequest {
    secret: String,
    device_name: Option<String>,
    remove_device: Option<i64>,
}

/// `POST /api/pair`: a pairing secret for a device token of its account, with the
/// pairing's sealed payload (the key slots). At the device limit `409 device_limit`
/// lists the devices with the payload (to open their names) and leaves the secret
/// unspent; the same request with `remove_device` removes one first.
async fn pair(
    State(state): State<HubState>,
    body: Result<Json<PairRequest>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let secret = Secret::from_text(&body.secret);
    let name = device_name(body.device_name.as_deref())?;
    let max_devices = state.config().quotas.max_devices;
    let remove = body.remove_device;
    let now = state.now();
    let paired = state
        .db(move |conn| store::pair(conn, &secret, max_devices, name.as_deref(), remove, now))
        .await?;
    let (device, payload) = match paired {
        Ok(paired) => paired,
        Err(limit) => {
            let body = json!({
                "error": "device_limit",
                "message": HubError::DeviceLimit(Vec::new()).to_string(),
                "devices": device_list(&limit.devices, None),
                "payload": encode(&limit.payload),
            });
            return Ok((StatusCode::CONFLICT, Json(body)).into_response());
        }
    };
    let span = tracing::Span::current();
    span.record("library", device.library);
    span.record("account", device.account);
    tracing::info!(
        account = device.account,
        device = device.device,
        "device paired"
    );
    let mut body = issued_json(&device);
    body["payload"] = json!(encode(&payload));
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// `GET /api/account`: for a device its account (address parts, role) and the
/// library's stored bytes and publications and quotas; for a library's token the
/// library's, with its accounts, devices and records counted.
async fn account(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let rules = store::QuotaRules::of(&state.config());
    let now = state.now();
    let library = auth.library();
    let account = match auth {
        Auth::Device(device) => Some(device.account),
        Auth::Library(_) => None,
    };
    let (ids, usage, quotas, owner, suspended) = state
        .read(move |conn| {
            let owner = store::owner_account_opt(conn, library)?;
            // The counters for everyone; the sums (accounts, devices, records) only
            // for the library's own token, which asks rarely (Phase A).
            let usage = match account {
                None => json!(store::library_usage(conn, library)?),
                Some(_) => json!({
                    "bytes": store::library_bytes(conn, library)?,
                    "publications": store::library_publications(conn, library)?,
                }),
            };
            Ok((
                store::library_ids(conn, library)?,
                usage,
                store::effective_quotas(conn, library, &rules, now)?,
                owner
                    .map(|o| store::account_ids(conn, o))
                    .transpose()?
                    .map(|ids| ids.0),
                store::suspension(conn, library, account)?,
            ))
        })
        .await?;
    let mut body = json!({
        "suspended": suspended,
        "library": ids.0.to_string(),
        "handle": ids.1,
        "owner": owner.map(|o| o.to_string()),
        "usage": usage,
        "quotas": {
            "max_bytes": quotas.max_bytes,
            "max_publications": quotas.max_publications,
            "max_devices": quotas.max_devices,
        },
    });
    if let Auth::Device(device) = auth {
        let (id, name, role, has_password, has_recovery, delete_at) = state
            .read(move |conn| {
                let (id, name, role) = store::account_ids(conn, device.account)?;
                let has_password = store::bundle(conn, device.account).is_ok();
                Ok((
                    id,
                    name,
                    role,
                    has_password,
                    store::has_recovery(conn, device.account)?,
                    store::delete_at(conn, device.account)?,
                ))
            })
            .await?;
        body["account"] = json!(id.to_string());
        body["name"] = json!(name);
        body["role"] = json!(role.as_str());
        body["device"] = json!(device.device);
        // When the library's computer last checked in, if it lets its members know.
        body["library_online_at"] = json!(state.online_at(library));
        body["has_password"] = json!(has_password);
        // Told to the person's own devices only, never to the library.
        body["has_recovery"] = json!(has_recovery);
        // The admin's deletion, pending until then (S5): the reader asks to export.
        body["delete_at"] = json!(delete_at);
        // The other hubs this person's reader reads from directly (V3 Phase 59).
        body["reads_from"] = json!(state.reads_from(device.account).await?);
    }
    Ok(Json(body))
}

/// The body of the routes a device confirms with the current password.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    login_key: String,
}

/// Checks the current password of the device's account, counting failures against
/// the account (a growing delay, never a lock).
async fn confirm(state: &HubState, device: DeviceAuth, login_key: &str) -> Result<(), HubError> {
    let key = self::login_key(login_key)?;
    let keys = [LoginKey::Account(device.account)];
    let now = state.now();
    state
        .0
        .logins
        .check(&keys, now)
        .map_err(HubError::RateLimited)?;
    let result = state
        .db(move |conn| store::check_password(conn, device.account, &key))
        .await;
    match result {
        Ok(()) => {
            state.0.logins.succeed(keys[0]);
            Ok(())
        }
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!(account = device.account, "wrong current password");
            Err(HubError::InvalidLogin)
        }
        Err(e) => Err(e),
    }
}

/// `DELETE /api/account`: the device's account leaves its library (asks the current
/// password); the owner account cannot.
async fn leave(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<Confirm>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    if device.role == Role::Owner {
        return Err(HubError::Forbidden(
            "the owner account ends only with its library",
        ));
    }
    let body = json_body(body)?;
    confirm(&state, device, &body.login_key).await?;
    let now = state.now();
    state
        .db(move |conn| store::delete_account(conn, device.account, now))
        .await?;
    tracing::info!(account = device.account, "left the library");
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/bundle`: the salt, parameters, sealed key bundle and its revision of the
/// device's account (for a password change; `404` without a password).
async fn bundle(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let (prelogin, bundle) = state
        .read(move |conn| store::bundle(conn, device.account))
        .await?;
    Ok(Json(json!({
        "salt": encode(&prelogin.salt),
        "kdf": kdf_json(prelogin.kdf),
        "bundle": encode(&bundle.sealed),
        "rev": bundle.rev,
        "generations": bundle.generations,
        "recovery": bundle.recovery_generations.map(|g| json!({ "generations": g })),
        "recovery_rev": bundle.recovery_rev,
    })))
}

/// The body of `POST /api/password`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePassword {
    login_key: String,
    new: PasswordBody,
    rev: i64,
}

/// `POST /api/password`: replaces the password of the device's account (asks the
/// current one) if the bundle is still at the revision `rev` the device read
/// (`409 bundle_changed` otherwise); the account's other devices are told on their
/// next sync.
async fn change_password(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<ChangePassword>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let password = body.new.parse()?;
    confirm(&state, device, &body.login_key).await?;
    let now = state.now();
    let rev = body.rev;
    state
        .db(move |conn| {
            store::set_password(
                conn,
                device.account,
                &password,
                "device",
                Some(device.device),
                Some(rev),
                now,
            )
        })
        .await?;
    tracing::info!(account = device.account, "password changed");
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/password/first`: the first password of the device's account, which has
/// none (V3 Phase 53.4: the account of the admin who registered a library, whose
/// computer is its one device; the device holds the keys, so no password is asked).
/// `409 bundle_changed` once it has one: then `POST /api/password` asks the current one.
async fn first_password(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<PasswordBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let password = json_body(body)?.parse()?;
    let now = state.now();
    state
        .db(move |conn| {
            if store::has_password(conn, device.account)? {
                return Err(HubError::BundleChanged);
            }
            store::set_password(
                conn,
                device.account,
                &password,
                "device",
                Some(device.device),
                None,
                now,
            )
        })
        .await?;
    tracing::info!(account = device.account, "first password set");
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/library/owner/release`: the library's owner account becomes an ordinary
/// member account (V3 Phase 53.4; a library of 0.27 upgraded asks once it holds a
/// device token for it). Nothing to do is no error.
async fn release_owner(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let released = state
        .db(move |conn| store::release_owner(conn, library))
        .await?;
    if released {
        tracing::info!(library, "owner account released");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/password/after-reset`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AfterReset {
    new: PasswordBody,
    rev: i64,
}

/// `POST /api/password/after-reset`: **Set a new password on this device** (V3 Phase
/// 43, S3) without the current one, which the person may never have known (the admin
/// may have used the reset link): only while the last change is a reset and from a
/// device signed in before it, once; the account's other devices are told. Rate
/// limited as a password check.
async fn password_after_reset(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<AfterReset>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let password = body.new.parse()?;
    let keys = [LoginKey::Account(device.account)];
    let now = state.now();
    state
        .0
        .logins
        .check(&keys, now)
        .map_err(HubError::RateLimited)?;
    let rev = body.rev;
    let result = state
        .db(move |conn| {
            store::set_password_after_reset(
                conn,
                device.account,
                device.device,
                &password,
                rev,
                now,
            )
        })
        .await;
    if let Err(HubError::Forbidden(_)) = result {
        state.0.logins.fail(&keys, now);
    }
    result?;
    tracing::info!(account = device.account, "password set after a reset");
    Ok(StatusCode::NO_CONTENT)
}

/// A recovery copy as a device sends it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryBody {
    login_key: String,
    sealed: String,
    generations: Vec<u32>,
}

/// The body of `PUT /api/recovery`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetRecovery {
    /// The current password's login key (required when the account has a password).
    password: Option<String>,
    /// The new copy; `None` removes it.
    recovery: Option<RecoveryBody>,
    rev: i64,
}

/// `PUT /api/recovery`: the hub's copy of the account's key slots under a new recovery
/// code (**New recovery code**; the old code opens nothing any more), or none. Asks the
/// current password when the account has one; `409 bundle_changed` when another
/// device wrote the copy since this one read `recovery_rev`.
async fn set_recovery(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<SetRecovery>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let has_password = state
        .db(move |conn| Ok(store::bundle(conn, device.account).is_ok()))
        .await?;
    match (&body.password, has_password) {
        (Some(key), true) => confirm(&state, device, key).await?,
        (None, false) => {}
        (None, true) => return Err(HubError::BadRequest("the current password is required")),
        (Some(_), false) => return Err(HubError::InvalidLogin),
    }
    let recovery = body
        .recovery
        .map(|r| -> Result<store::Recovery, HubError> {
            let key = login_key(&r.login_key)?;
            let sealed = decode(&r.sealed, MAX_BUNDLE_BYTES, "invalid recovery copy")?;
            if sealed.is_empty() {
                return Err(HubError::BadRequest("invalid recovery copy"));
            }
            Ok(store::Recovery {
                login_hash: store::login_hash(&key),
                sealed,
                generations: generations(&r.generations)?,
            })
        })
        .transpose()?;
    let rev = body.rev;
    let set = recovery.is_some();
    state
        .db(move |conn| store::set_recovery(conn, device.account, recovery.as_ref(), rev))
        .await?;
    tracing::info!(account = device.account, set, "recovery code changed");
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/recover/open`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverOpen {
    address: String,
    login_key: String,
}

/// The rate-limit keys of a recovery of `name.handle` from `client`, checked first.
fn recovery_keys(
    state: &HubState,
    name: &str,
    handle: &str,
    client: Option<std::net::IpAddr>,
    now: i64,
) -> Result<Vec<LoginKey>, HubError> {
    let mut keys = vec![address_key(name, handle)];
    keys.extend(client.map(LoginKey::Client));
    state
        .0
        .logins
        .check(&keys, now)
        .map_err(HubError::RateLimited)?;
    Ok(keys)
}

/// `POST /api/recover/open`: the hub's copy of an account's key slots for its
/// recovery code's login (the recovery page opens it with the code). An unknown
/// address, an account without a code and a wrong code are all `invalid_login`, and
/// failures slow the address and the client down as a sign-in's do.
async fn recover_open(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<RecoverOpen>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let (name, handle) = parse_sign_in(&body.address)
        .ok_or(HubError::BadRequest("invalid address (name.library)"))?;
    let key = login_key(&body.login_key)?;
    let now = state.now();
    let keys = recovery_keys(&state, &name, &handle, client, now)?;
    let result = state
        .db(move |conn| store::recovery_copy(conn, &name, &handle, &key))
        .await;
    match result {
        Ok((_, sealed)) => Ok(Json(json!({ "recovery": encode(&sealed) }))),
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!("failed recovery");
            Err(HubError::InvalidLogin)
        }
        Err(e) => Err(e),
    }
}

/// The body of `POST /api/recover`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoverBody {
    address: String,
    login_key: String,
    password: PasswordBody,
    device_name: Option<String>,
    remove_device: Option<i64>,
}

/// `POST /api/recover`: a new password for an account whose recovery code's login is
/// right, set on the recovery page (S3), and this browser as a device; the other
/// devices stay signed in and are told (S2). At the device limit as `POST /api/login`.
async fn recover(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<RecoverBody>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let (name, handle) = parse_sign_in(&body.address)
        .ok_or(HubError::BadRequest("invalid address (name.library)"))?;
    let key = login_key(&body.login_key)?;
    let password = body.password.parse()?;
    let device_name = device_name(body.device_name.as_deref())?;
    let now = state.now();
    let keys = recovery_keys(&state, &name, &handle, client, now)?;
    let max_devices = state.config().quotas.max_devices;
    let remove = body.remove_device;
    let result = state
        .db(move |conn| {
            store::recover(
                conn,
                &name,
                &handle,
                &key,
                &password,
                device_name.as_deref(),
                remove,
                max_devices,
                now,
            )
        })
        .await;
    let device = match result {
        Ok(device) => device,
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!("failed recovery");
            return Err(HubError::InvalidLogin);
        }
        Err(e) => return Err(e),
    };
    state.0.logins.succeed(keys[0]);
    let span = tracing::Span::current();
    span.record("library", device.library);
    span.record("account", device.account);
    tracing::info!(
        account = device.account,
        device = device.device,
        "recovered with the code"
    );
    Ok(issued(device))
}

/// `GET /api/library/vault` (the library's token only, V3 Phase 48.1): the
/// revision, size and time of the library's vault (`vault` null without one) and a
/// restore from its recovery code that waits (`recovery` null without one), which the
/// library shows its admin with **Cancel**.
async fn get_vault(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let (vault, pending) = state
        .read(move |conn| super::recovery::state(conn, library))
        .await?;
    Ok(Json(json!({
        "vault": vault.map(|v| json!({
            "rev": v.rev,
            "size": v.size,
            "updated_at": v.updated_at,
        })),
        "recovery": pending.map(|p| json!({
            "started_at": p.started_at,
            "ready_at": p.ready_at,
        })),
    })))
}

/// The body of `PUT /api/library/vault`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PutVault {
    data: String,
    rev: i64,
    login_key: Option<String>,
}

/// `PUT /api/library/vault` (the library's token only): the library's vault sealed
/// under its recovery code, if it is still at `rev` (0 for the first); `login_key`
/// (the recovery login of a new code) with the first vault and with a new code, which
/// also ends a restore started with the old one. `409 bundle_changed` when the vault
/// moved on, `413 too_large` above `[libraries] max_vault_bytes`.
async fn put_vault(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<PutVault>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    let max = state.config().libraries.max_vault_bytes;
    let data = decode(
        &body.data,
        usize::try_from(max).unwrap_or(usize::MAX),
        "invalid vault",
    )?;
    let key = body.login_key.as_deref().map(login_key).transpose()?;
    let (rev, new_code) = (body.rev, key.is_some());
    let now = state.now();
    let rev = state
        .db(move |conn| {
            super::recovery::put_vault(conn, library, &data, key.as_deref(), rev, max, now)
        })
        .await?;
    tracing::info!(library, rev, new_code, "library vault written");
    Ok(Json(json!({ "rev": rev })))
}

/// `DELETE /api/library/recovery` (the library's token only): cancels a restore of
/// the library from its recovery code that waits; `404` without one.
async fn cancel_library_recovery(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let now = state.now();
    let cancelled = state
        .db(move |conn| super::recovery::cancel(conn, library, now))
        .await?;
    if !cancelled {
        return Err(HubError::NotFound);
    }
    tracing::warn!(
        library,
        "a restore of the library was cancelled by its token"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/library-recovery/start` and `/finish`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryRecoveryBody {
    handle: String,
    login_key: String,
}

/// The rate-limit keys of a restore of the library `handle` from `client`, checked
/// first: the handle (so a stranger cannot flood a library with notices of restores)
/// and the client.
fn library_recovery_keys(
    state: &HubState,
    handle: &str,
    client: Option<std::net::IpAddr>,
    now: i64,
) -> Result<Vec<LoginKey>, HubError> {
    // A name cannot hold a space, so this never meets an account's address.
    let mut keys = vec![LoginKey::Address(
        Sha256::digest(format!("library {handle}").as_bytes()).into(),
    )];
    keys.extend(client.map(LoginKey::Client));
    state
        .0
        .logins
        .check(&keys, now)
        .map_err(HubError::RateLimited)?;
    Ok(keys)
}

/// `POST /api/library-recovery/start` (V3 Phase 48.1, S36): starts a restore of the
/// library `handle` with its recovery code's login; answers when it is ready
/// (`ready_at`, `[libraries] recovery_delay_hours` from the first start: a second start
/// does not move it). An unknown handle, a library without a code and a wrong code
/// are all `invalid_login`, and failures slow the handle and the client down as a
/// sign-in's do.
async fn library_recovery_start(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<LibraryRecoveryBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let handle = label(&body.handle, "invalid handle")?;
    let key = login_key(&body.login_key)?;
    let now = state.now();
    let keys = library_recovery_keys(&state, &handle, client, now)?;
    let delay = i64::from(state.config().libraries.recovery_delay_hours) * 3600;
    let result = state
        .db(move |conn| super::recovery::start(conn, &handle, &key, delay, now))
        .await;
    match result {
        Ok((library, ready_at)) => {
            state.0.logins.succeed(keys[0]);
            tracing::Span::current().record("library", library);
            tracing::warn!(library, ready_at, "a restore of the library was started");
            Ok(Json(json!({ "ready_at": ready_at })))
        }
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!("failed library recovery");
            Err(HubError::InvalidLogin)
        }
        Err(e) => Err(e),
    }
}

/// `POST /api/library-recovery/finish`: once the restore's delay is over, a new token
/// for the library (the old one stops working) with its public id and its vault.
/// `409 recovery_pending` (with `ready_at`) before its time, `409
/// recovery_not_started` without a restore that waits (never started, or cancelled by
/// the library); `invalid_login` as for the start.
async fn library_recovery_finish(
    State(state): State<HubState>,
    Extension(ClientKey(client)): Extension<ClientKey>,
    body: Result<Json<LibraryRecoveryBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let handle = label(&body.handle, "invalid handle")?;
    let key = login_key(&body.login_key)?;
    let now = state.now();
    let keys = library_recovery_keys(&state, &handle, client, now)?;
    let result = state
        .db(move |conn| super::recovery::finish(conn, &handle, &key, now))
        .await;
    let restored = match result {
        Ok(restored) => restored,
        Err(HubError::InvalidLogin) => {
            state.0.logins.fail(&keys, now);
            tracing::info!("failed library recovery");
            return Err(HubError::InvalidLogin);
        }
        Err(e) => return Err(e),
    };
    state.0.logins.succeed(keys[0]);
    tracing::Span::current().record("library", restored.library);
    tracing::warn!(
        library = restored.library,
        "the library was restored from its recovery code"
    );
    Ok(Json(json!({
        "library": restored.public_id.to_string(),
        "token": restored.token.as_str(),
        "vault": encode(&restored.vault),
    })))
}

/// `POST /api/name`: always refused (`name_fixed`): a name is chosen for good (V3
/// Phase 54). Kept for the libraries of 0.27 and before, which still offer it.
async fn change_name(Extension(auth): Extension<Auth>) -> Result<StatusCode, HubError> {
    device_only(auth)?;
    Err(HubError::NameFixed)
}

/// `GET /api/devices`: the devices of the device's account.
async fn devices(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let list = state
        .read(move |conn| store::devices(conn, device.account))
        .await?;
    Ok(Json(
        json!({ "devices": device_list(&list, Some(device.device)) }),
    ))
}

/// `DELETE /api/devices/{id}`: removes a device of the device's account: the calling
/// one without more, another one with the current password (`{"login_key": …}`), or
/// without one when the account has no password (V3 Phase 53.4: an account paired
/// only, as the library's first admin's; any of its devices could pair another).
async fn remove_device(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let id: i64 = id.parse().map_err(|_| HubError::NotFound)?;
    if id != device.device {
        let has_password = state
            .db(move |conn| store::has_password(conn, device.account))
            .await?;
        match (optional_json::<Confirm>(body)?, has_password) {
            (Some(body), true) => confirm(&state, device, &body.login_key).await?,
            (None, false) => {}
            (None, true) => return Err(HubError::BadRequest("the current password is needed")),
            (Some(_), false) => return Err(HubError::InvalidLogin),
        }
    }
    let removed = state
        .db(move |conn| store::remove_device(conn, device.account, id))
        .await?;
    if !removed {
        return Err(HubError::NotFound);
    }
    tracing::info!(account = device.account, device = id, "device removed");
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `PUT /api/devices/{id}/name`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceNameBody {
    name: Option<String>,
}

/// `PUT /api/devices/{id}/name`: the calling device names itself (sealed under the
/// account key, which a device signing in learns only after the sign-in); another
/// device's name is not changed.
async fn rename_device(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
    body: Result<Json<DeviceNameBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let id: i64 = id.parse().map_err(|_| HubError::NotFound)?;
    if id != device.device {
        return Err(HubError::Forbidden("a device names only itself"));
    }
    let name = device_name(json_body(body)?.name.as_deref())?;
    state
        .db(move |conn| store::set_device_name(conn, device.account, id, name.as_deref()))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/library`: the library deletes itself on the hub with all its
/// accounts, devices, publications and records.
async fn delete_library(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let now = state.now();
    let ids = state
        .db(move |conn| store::delete_library(conn, library, now))
        .await?
        .ok_or(HubError::NotFound)?;
    state
        .files(move |blobs| {
            for id in &ids {
                blobs.remove(id)?;
            }
            Ok(())
        })
        .await?;
    tracing::info!(library, "library deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/library/handle`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandleBody {
    handle: String,
}

/// `POST /api/library/handle`: changes the library's handle (every member's
/// address) before its first use, to correct it; the old one is free at once. Refused
/// (`handle_held`) once the library was used or established.
async fn change_handle(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<HandleBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    let handle = label(&body.handle, "invalid handle")?;
    state
        .db(move |conn| store::set_handle(conn, library, &handle))
        .await?;
    tracing::info!(library, "handle changed");
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/library/keys` (the library's token): its published key set, if any, the
/// generation a first set must exceed, and whether it has a card.
async fn get_library_keys(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let (keys, floor, card) = state
        .read(move |conn| {
            Ok((
                super::library_keys::current(conn, library)?,
                super::library_keys::floor(conn, library)?,
                super::library_keys::card(conn, library)?.is_some(),
            ))
        })
        .await?;
    Ok(Json(json!({ "keys": keys, "floor": floor, "card": card })))
}

/// The body of `PUT /api/library/keys`.
#[derive(Deserialize)]
struct KeysBody {
    keys: shelfgauge_core::card::KeySet,
    #[serde(default)]
    change: Option<shelfgauge_core::card::SignedJson>,
}

/// `PUT /api/library/keys` (the library's token): publishes its key set, the first
/// as it comes, a later one with a change signed by the current set (S35).
async fn put_library_keys(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<KeysBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    let change = (body.change.as_ref())
        .map(|c| c.decode(shelfgauge_core::card::MAX_DOCUMENT_BYTES))
        .transpose()
        .map_err(|_| HubError::KeyChange("the change is not readable"))?;
    let max_changes = state.config().lookup.max_key_changes;
    let now = state.now();
    let put = state
        .db(move |conn| {
            super::library_keys::put_keys(
                conn,
                library,
                &body.keys,
                change.as_ref(),
                max_changes,
                now,
            )
        })
        .await?;
    let put = match put {
        super::library_keys::Put::Same => "same",
        super::library_keys::Put::First => "first",
        super::library_keys::Put::Changed => "changed",
    };
    if put != "same" {
        tracing::info!(library, put, "library keys published");
    }
    Ok(Json(json!({ "put": put })))
}

/// The query of `PUT /api/library/card`.
#[derive(Deserialize)]
struct CardQuery {
    /// `1`: the library's software reads letters (V3 Phase 53), noted with the card so
    /// a library that turns On request takes letters at once.
    letters: Option<String>,
}

/// `PUT /api/library/card` (the library's token): publishes its signed card, checked
/// against its current keys, its handle and the hub's policy (S7).
async fn put_library_card(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    query: Result<Query<CardQuery>, QueryRejection>,
    body: Result<Json<shelfgauge_core::card::SignedJson>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let letters = query.is_ok_and(|Query(q)| q.letters.as_deref() == Some("1"));
    let max = state.config().lookup.max_card_bytes as usize;
    let signed = json_body(body)?.decode(max).map_err(|e| match e {
        shelfgauge_core::card::CardError::Policy(_) => HubError::TooLarge,
        _ => HubError::InvalidCard("the card is not readable"),
    })?;
    let now = state.now();
    state
        .db(move |conn| {
            super::library_keys::put_card(conn, library, &signed, max, now)?;
            if letters {
                super::mail::mark_reads_letters(conn, library)?;
            }
            Ok(())
        })
        .await?;
    tracing::info!(library, "library card published");
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/lookup`.
#[derive(Deserialize)]
struct LookupBody {
    /// The address; or empty with `account`.
    #[serde(default)]
    address: String,
    /// A person by the public id the reader keeps of them (hex): their mail key again
    /// after a refusal for a changed key (V3 Phase 53).
    #[serde(default)]
    account: Option<String>,
    /// With `account`: their hub, when it is another one (V3 Phase 58.2).
    #[serde(default)]
    hub: Option<String>,
    /// The generation the reader pinned: the answer brings the changes after it.
    #[serde(default)]
    since: Option<u32>,
}

/// A person as a lookup answers (V3 Phase 53): their public ids, address and mail key.
fn person_json(
    person: &super::mail::Person,
    key: Option<super::mail::MailKey>,
) -> serde_json::Value {
    json!({
        "kind": "person",
        "account": person.public_id.to_string(),
        "library": person.library_public.to_string(),
        "address": person.address,
        "mail": key.map(|k| json!({
            "generation": k.generation,
            "public": URL_SAFE_NO_PAD.encode(k.public),
        })),
    })
}

/// A person of another hub as a lookup answers: [`person_json`] with their `hub`.
fn elsewhere_json(hub: &str, person: &super::mailbox::Stamp) -> serde_json::Value {
    json!({
        "kind": "person",
        "hub": hub,
        "account": person.account.to_string(),
        "library": person.library.to_string(),
        "address": person.address,
        "mail": person.mail.map(|k| json!({
            "generation": k.generation,
            "public": URL_SAFE_NO_PAD.encode(k.public),
        })),
    })
}

/// `POST /api/lookup` (a signed-in device, S34): the library at an address on this
/// hub, its keys, card and key changes, or a person and their mail key; `410 gone` for
/// an address held after its holder was deleted (V3 Phase 54), which counts as unknown
/// too; `404 no_such_address` honestly otherwise. The address is in the body, never in a URL; it is not logged (a found library by its
/// number). Per account `[lookup] per_hour` lookups and `unknown_per_day` unknown
/// answers; once the latter are used up every lookup waits, so guessing costs.
async fn lookup(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Result<Json<LookupBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    use shelfgauge_core::address::{Address, Here, parse};
    let device = device_only(auth)?;
    let body = json_body(body)?;
    if body.address.len() > 300 {
        return Err(HubError::BadRequest("invalid address"));
    }
    let account = device.account;
    if let Some(id) = &body.account {
        let id: AccountId = id
            .parse()
            .map_err(|_| HubError::BadRequest("invalid account"))?;
        if let Some(hub) = other_hub(&state, body.hub.as_deref())? {
            let wanted = super::remote::PersonOp::Account(id.to_string());
            let found = person_elsewhere(&state, device, &hub, wanted).await?;
            return Ok(Json(elsewhere_json(&hub, &found)));
        }
        let now = Instant::now();
        if let Err(wait) = state.0.lookups.begin(account, now) {
            return Err(HubError::RateLimited(wait));
        }
        let found = state
            .db(move |conn| {
                Ok(match super::mail::person_by_id(conn, &id)? {
                    Some(p) => {
                        let key = super::mail::key_of(conn, p.account)?;
                        Some(person_json(&p, key))
                    }
                    None => None,
                })
            })
            .await?;
        return found.map(Json).ok_or(HubError::NoSuchAddress);
    }
    let host = own_host(&headers, &uri);
    let here = Here { hub: &host };
    let (handle, name) = match parse(&body.address, here) {
        Ok(Address::Library { hub, handle }) if !is_own_hub(&state, &host, &hub) => {
            return lookup_elsewhere(&state, device, &hub, handle, body.since).await;
        }
        Ok(Address::Library { handle, .. }) => (handle, None),
        Ok(Address::Person { hub, name, handle }) if !is_own_hub(&state, &host, &hub) => {
            let wanted = super::remote::PersonOp::Address(format!("{name}.{handle}"));
            let found = person_elsewhere(&state, device, &hub, wanted).await?;
            return Ok(Json(elsewhere_json(&hub, &found)));
        }
        // A person (V3 Phase 53): their mail key, for a letter.
        Ok(Address::Person { name, handle, .. }) => (handle, Some(name)),
        Ok(_) => return Err(HubError::NotALibrary),
        Err(_) => return Err(HubError::BadRequest("invalid address")),
    };
    begin_lookup(&state, account)?;
    let unknown = |held: bool| Err(unknown_address(&state, account, held));
    if let Some(name) = name {
        let found = state
            .db(move |conn| {
                Ok(match super::mail::person(conn, &handle, &name)? {
                    Some(p) => {
                        let key = super::mail::key_of(conn, p.account)?;
                        Ok(person_json(&p, key))
                    }
                    None => Err(store::address_held(conn, &handle, Some(&name))?),
                })
            })
            .await?;
        return match found {
            Ok(found) => {
                tracing::debug!("person looked up");
                Ok(Json(found))
            }
            Err(held) => unknown(held),
        };
    }
    let since = body.since;
    let looked = state
        .db(
            move |conn| match super::library_keys::lookup(conn, &handle, since)? {
                Some(looked) => Ok(Ok(looked)),
                None => Ok(Err(store::address_held(conn, &handle, None)?)),
            },
        )
        .await?;
    match looked {
        Ok(looked) => {
            tracing::debug!(found = looked.library, "library looked up");
            Ok(Json(
                serde_json::to_value(looked.found)
                    .map_err(|e| HubError::Io(std::io::Error::other(e)))?,
            ))
        }
        Err(held) => unknown(held),
    }
}

/// Whether the hub `hub` of an address is this one: the `host` the request names, or
/// the hub's name for other hubs.
fn is_own_hub(state: &HubState, host: &str, hub: &str) -> bool {
    hub == host || state.config().network_name().as_deref() == Some(hub)
}

/// [`lookup`] of the library `handle` of another hub, through that hub (V3 Phase 58):
/// the same answer, which the reader judges by its signatures. Counted as a lookup and
/// as a request to other hubs; a library in probation reaches none.
async fn lookup_elsewhere(
    state: &HubState,
    device: DeviceAuth,
    hub: &str,
    handle: String,
    since: Option<u32>,
) -> Result<Json<serde_json::Value>, HubError> {
    let (library, by) = (device.library, device.account);
    let found = found_elsewhere(state, library, by, hub, handle, since).await?;
    Ok(Json(json!(found)))
}

/// Counts a lookup on another hub of `by` ([`bucket`]), of `library`; refused for a library
/// in probation, and when this hub exchanges with none.
async fn begin_elsewhere(state: &HubState, library: i64, by: i64) -> Result<(), HubError> {
    let config = state.config();
    if config.network_name().is_none() {
        return Err(HubError::OtherHub);
    }
    let now = state.now();
    state
        .read(move |conn| super::mailbox::check_probation(conn, library, &config, now))
        .await?;
    begin_lookup(state, by)?;
    (state.0.network.by_account)
        .begin(by, Instant::now())
        .map_err(HubError::RateLimited)
}

/// The person `wanted` of the hub `hub`, through that hub (V3 Phase 58.2), counted as
/// [`found_elsewhere`] is.
async fn person_elsewhere(
    state: &HubState,
    device: DeviceAuth,
    hub: &str,
    wanted: super::remote::PersonOp,
) -> Result<super::mailbox::Stamp, HubError> {
    let by = device.account;
    begin_elsewhere(state, device.library, by).await?;
    let found = state.person_elsewhere(by, hub, wanted).await;
    if matches!(found, Err(HubError::NoSuchAddress | HubError::AddressGone)) {
        state.0.unknown_lookups.count(by);
    }
    found
}

/// The library `handle` of the hub `hub`, for `library`, counted for `by` ([`bucket`]).
async fn found_elsewhere(
    state: &HubState,
    library: i64,
    by: i64,
    hub: &str,
    handle: String,
    since: Option<u32>,
) -> Result<shelfgauge_core::card::Found, HubError> {
    begin_elsewhere(state, library, by).await?;
    let op = super::network::LookupOp {
        handle: handle.clone(),
        since,
    };
    match state.forward(hub, by, super::network::LOOKUP, op).await {
        Ok(found) => {
            let found: shelfgauge_core::card::Found =
                serde_json::from_value(found).map_err(|_| HubError::PeerUnreachable)?;
            if found.handle != handle || found.library.parse::<AccountId>().is_err() {
                return Err(HubError::PeerUnreachable);
            }
            tracing::debug!("library of another hub looked up");
            Ok(found)
        }
        Err(e @ (HubError::NoSuchAddress | HubError::AddressGone)) => {
            state.0.unknown_lookups.count(by);
            Err(e)
        }
        Err(e) => Err(e),
    }
}

/// The library `op` names, looked up for another hub ([`super::network::receive`]);
/// `own` is this hub's name. A library whose card names another host (it uses the hub
/// by a second name) is refused: elsewhere its card would look like changed keys.
pub(super) async fn lookup_for_peer(
    state: &HubState,
    own: &str,
    op: super::network::LookupOp,
) -> Result<serde_json::Value, HubError> {
    let handle = normalize_label(&op.handle)
        .filter(|h| *h == op.handle)
        .ok_or(HubError::BadRequest("invalid handle"))?;
    let found = state
        .read(move |conn| {
            Ok(
                match super::library_keys::lookup(conn, &handle, op.since)? {
                    Some(looked) => Ok(looked.found),
                    None => Err(store::address_held(conn, &handle, None)?),
                },
            )
        })
        .await?;
    match found {
        Ok(found) => {
            let named = (found.card.as_ref())
                .and_then(|c| c.decode(shelfgauge_core::card::MAX_DOCUMENT_BYTES).ok())
                .and_then(|signed| shelfgauge_core::card::Card::read(&signed).ok());
            if named.is_some_and(|card| card.hub != own) {
                return Err(HubError::NoExchange);
            }
            Ok(json!(found))
        }
        Err(true) => Err(HubError::AddressGone),
        Err(false) => Err(HubError::NoSuchAddress),
    }
}

/// This hub's name as the request addressed it. HTTP/2 carries the host only in the
/// URI's authority (Phase A: h2c from the proxy), as `web::security::request_host` reads
/// it.
fn own_host(headers: &HeaderMap, uri: &axum::http::Uri) -> String {
    (headers.get(header::HOST))
        .and_then(|h| h.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .and_then(shelfgauge_core::address::normalize_hub)
        .unwrap_or_default()
}

/// Counts a lookup of `by`: an account, or a library as the negative of its id
/// ([`bucket`]); refused once the hour's lookups or the day's unknown answers are used up.
fn begin_lookup(state: &HubState, by: i64) -> Result<(), HubError> {
    let now = Instant::now();
    if let Err(wait) = state.0.unknown_lookups.check(by, now) {
        tracing::debug!("refused a lookup: no unknown lookups left today");
        return Err(HubError::RateLimited(wait));
    }
    if let Err(wait) = state.0.lookups.begin(by, now) {
        tracing::debug!("refused a lookup: the hour's lookups are used up");
        return Err(HubError::RateLimited(wait));
    }
    Ok(())
}

/// The answer to a lookup of `by` that found nothing, counted; `held`: the address was
/// someone's before.
fn unknown_address(state: &HubState, by: i64, held: bool) -> HubError {
    state.0.unknown_lookups.count(by);
    if held {
        HubError::AddressGone
    } else {
        HubError::NoSuchAddress
    }
}

/// The body of `POST /api/library/lookup`.
#[derive(Deserialize)]
struct LibraryLookupBody {
    address: String,
    /// The library's software keeps a library of another hub apart by its hub (V3 Phase
    /// 58.1); an older one would keep the bare id.
    #[serde(default)]
    remote: bool,
}

/// `POST /api/library/lookup` (the library's token only, V3 Phase 56.4): the public id
/// and handle of another library of this hub, so that the library can trust it before
/// any of its people asked. Never a person, and nothing else of the library found. The
/// limits and answers of [`lookup`], counted for the library. With `remote` also a library
/// of another hub: its id there, with `hub`.
async fn lookup_by_library(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Result<Json<LibraryLookupBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    use shelfgauge_core::address::{Address, Here, parse};
    let library = library_only(auth)?;
    let body = json_body(body)?;
    if body.address.len() > 300 {
        return Err(HubError::BadRequest("invalid address"));
    }
    let host = own_host(&headers, &uri);
    let handle = match parse(&body.address, Here { hub: &host }) {
        Ok(Address::Library { handle, hub }) if is_own_hub(&state, &host, &hub) => handle,
        Ok(Address::Library { handle, hub }) if body.remote => {
            let found = found_elsewhere(&state, library, -library, &hub, handle, None).await?;
            return Ok(Json(json!({
                "library": found.library, "handle": found.handle, "hub": hub,
            })));
        }
        Ok(Address::Library { .. }) => return Err(HubError::OtherHub),
        Ok(_) => return Err(HubError::NotALibrary),
        Err(_) => return Err(HubError::BadRequest("invalid address")),
    };
    begin_lookup(&state, -library)?;
    let looked = state
        .db(
            move |conn| match super::library_keys::lookup(conn, &handle, None)? {
                Some(looked) => Ok(Ok(looked)),
                None => Ok(Err(store::address_held(conn, &handle, None)?)),
            },
        )
        .await?;
    match looked {
        Ok(looked) if looked.library == library => {
            Err(HubError::BadRequest("the library's own address"))
        }
        Ok(looked) => {
            tracing::debug!(library, found = looked.library, "library looked up");
            Ok(Json(json!({
                "library": looked.found.library,
                "handle": looked.found.handle,
            })))
        }
        Err(held) => Err(unknown_address(&state, -library, held)),
    }
}

/// `GET /api/library/accounts`: the library's accounts with their addresses' names,
/// device counts and last syncs.
async fn members(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let list = state
        .read(move |conn| store::members(conn, library))
        .await?;
    let days = state.config().libraries.expiry_days;
    let warning = i64::from(state.config().libraries.expiry_warning_days) * store::DAY;
    let accounts: Vec<_> = list
        .into_iter()
        .map(|m| {
            // The owner account lives with its library.
            let expires_at = (m.role == Role::Reader)
                .then(|| expires_at(m.active_at, days))
                .flatten();
            json!({
                "active_at": m.active_at,
                "expires_at": expires_at,
                "expiry_warning_at": expires_at.map(|at| at - warning),
                "delete_at": m.delete_at,
                "id": m.id.to_string(),
                "name": m.name,
                "role": m.role.as_str(),
                "has_password": m.has_password,
                "devices": m.devices,
                "last_seen_at": m.last_seen_at,
                "created_at": m.created_at,
                "invite": m.invite_id.map(|id| id.to_string()),
            })
        })
        .collect();
    Ok(Json(json!({ "accounts": accounts })))
}

/// When an account last active at `active_at` expires with `[libraries] expiry_days`
/// `days` (`None`: never).
fn expires_at(active_at: i64, days: u32) -> Option<i64> {
    (days > 0).then(|| active_at + i64::from(days) * store::DAY)
}

/// The account `id` (public, from the path) of the library.
async fn member(state: &HubState, library: i64, id: &str) -> Result<i64, HubError> {
    let id = public_id(id)?;
    state
        .db(move |conn| store::library_account(conn, library, &id))
        .await
}

/// `DELETE /api/library/accounts/{id}`: deletes a member's account with its devices
/// and records (not the owner's) after `[libraries] deletion_delay_days` (S5): until
/// then it is read only and its devices show the date, so the person can export.
/// Answers `{ "delete_at": <time> }`, `null` when it was deleted at once (no delay).
/// `POST .../keep` cancels.
async fn delete_member(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let account = member(&state, library, &id).await?;
    let days = state.config().libraries.deletion_delay_days;
    if days == 0 {
        let now = state.now();
        state
            .db(move |conn| store::delete_account(conn, account, now))
            .await?;
        tracing::info!(library, account, "member removed");
        return Ok(Json(json!({ "delete_at": null })));
    }
    let at = state.now() + i64::from(days) * store::DAY;
    let delete_at = state
        .db(move |conn| store::mark_for_deletion(conn, account, at))
        .await?;
    state.0.held.signal(Topic::Account(account));
    tracing::info!(library, account, delete_at, "member marked for deletion");
    Ok(Json(json!({ "delete_at": delete_at })))
}

/// `POST /api/library/accounts/{id}/keep`: cancels the pending deletion of a member's
/// account (only the library's admin cancels).
async fn keep_member(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let account = member(&state, library, &id).await?;
    let cancelled = state
        .db(move |conn| store::cancel_deletion(conn, account))
        .await?;
    if cancelled {
        state.0.held.signal(Topic::Account(account));
        tracing::info!(library, account, "member deletion cancelled");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/library/accounts/{id}/devices`: signs every device of an account out.
async fn sign_out_member(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let account = member(&state, library, &id).await?;
    let removed = state
        .db(move |conn| store::remove_all_devices(conn, account))
        .await?;
    tracing::info!(library, account, count = removed, "all devices signed out");
    Ok(Json(json!({ "removed": removed })))
}

/// The body of `POST /api/library/accounts/{id}/restore`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreBody {
    records: Vec<RestoreRecord>,
}

/// A personal record of the library's sealed backup, as it lay on the hub.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreRecord {
    id: String,
    data: String,
}

/// `POST /api/library/accounts/{id}/restore`: puts a member's personal records back
/// from the library's sealed backup, unchanged, with new sequence numbers; only while
/// the account holds no personal record but those of the restore's earlier batches
/// (`409 not_empty` otherwise), so it never overwrites what the person's devices
/// wrote. At most [`MAX_SYNC_RECORDS`] records per call.
async fn restore_member(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
    body: Result<Json<RestoreBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let account = member(&state, library, &id).await?;
    if state
        .db(move |conn| store::account_suspended(conn, account))
        .await?
    {
        return Err(HubError::Suspended);
    }
    let body = json_body(body)?;
    if body.records.len() > MAX_SYNC_RECORDS {
        return Err(HubError::TooLarge);
    }
    let mut changes = Vec::with_capacity(body.records.len());
    for record in body.records {
        if !valid_record_id(&record.id) {
            return Err(HubError::BadRequest("invalid record id"));
        }
        changes.push(RecordChange {
            kind: PERSONAL_KIND.to_owned(),
            id: record.id,
            data: Some(decode(
                &record.data,
                MAX_RECORD_BYTES,
                "invalid record data",
            )?),
            base: None,
        });
    }
    let quotas = store::QuotaRules::of(&state.config());
    let total = state.config().max_total_bytes();
    let now = state.now();
    let count = changes.len();
    state
        .db(move |conn| {
            store::restore_records(
                conn,
                library,
                account,
                PERSONAL_KIND,
                &changes,
                &quotas,
                total,
                now,
            )
        })
        .await?;
    state.0.held.signal(Topic::Account(account));
    tracing::info!(library, account, count, "personal records restored");
    Ok(Json(json!({ "restored": count })))
}

/// The body of `POST /api/library/invites`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewInvite {
    account: Option<String>,
    payload: String,
    days: Option<u32>,
}

/// `POST /api/library/invites`: a member invite for a new person, or with `account`
/// a password reset of that member; the secret is answered once. Without `days` it is
/// valid as long as the hub allows (`member_invite_max_days`).
async fn create_invite(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<NewInvite>, JsonRejection>,
) -> Result<Response, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    let payload = decode(&body.payload, MAX_PAYLOAD_BYTES, "invalid payload")?;
    let config = state.config();
    let max = config.libraries.member_invite_max_days;
    let rules = store::InviteRules::of(&config.libraries);
    let days = body.days.unwrap_or(max).clamp(1, max);
    let account = match body.account.as_deref() {
        Some(id) => Some(member(&state, library, id).await?),
        None => None,
    };
    let now = state.now();
    let (secret, id, expires_at) = state
        .db(move |conn| {
            store::create_member_invite(conn, library, account, &payload, days, &rules, now)
        })
        .await?;
    tracing::info!(library, reset = account.is_some(), "member invite created");
    let body = json!({
        "id": id.to_string(),
        "secret": secret.as_str(),
        "expires_at": expires_at,
    });
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// `DELETE /api/library/invites/{id}`: withdraws a pending member invite.
async fn withdraw_invite(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let id = public_id(&id)?;
    let deleted = state
        .db(move |conn| store::delete_member_invite(conn, library, &id))
        .await?;
    if !deleted {
        return Err(HubError::NotFound);
    }
    tracing::info!(library, "member invite withdrawn");
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/library/owner/password`: sets the owner account's password without an
/// old one (the library holds that account's key anyway).
async fn set_owner_password(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<PasswordBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let password = json_body(body)?.parse()?;
    let now = state.now();
    state
        .db(move |conn| {
            let owner = store::owner_account(conn, library)?;
            store::set_password(conn, owner, &password, "library", None, None, now)
        })
        .await?;
    tracing::info!(library, "owner password set");
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/library/owner/name`: always refused, as [`change_name`].
async fn set_owner_name(Extension(auth): Extension<Auth>) -> Result<StatusCode, HubError> {
    library_only(auth)?;
    Err(HubError::NameFixed)
}

/// `GET /api/library/owner/devices`: the owner account's devices.
async fn owner_devices(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let list = state
        .read(move |conn| store::devices(conn, store::owner_account(conn, library)?))
        .await?;
    Ok(Json(json!({ "devices": device_list(&list, None) })))
}

/// `DELETE /api/library/owner/devices/{id}`: removes a device of the owner account.
async fn remove_owner_device(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let id: i64 = id.parse().map_err(|_| HubError::NotFound)?;
    let removed = state
        .db(move |conn| store::remove_device(conn, store::owner_account(conn, library)?, id))
        .await?;
    if !removed {
        return Err(HubError::NotFound);
    }
    tracing::info!(library, device = id, "owner device removed");
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/pairings`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPairing {
    /// The key slots sealed under the link's one-time key.
    payload: String,
    /// The current password's login key: asked of a device whose account has a
    /// password.
    login_key: Option<String>,
}

/// `POST /api/pairings`: a one-time pairing secret with its sealed payload, for the
/// owner account (the library's token) or the device's own account (**Add a device**;
/// asks the current password when the account has one). Refused while suspended.
async fn create_pairing(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<NewPairing>, JsonRejection>,
) -> Result<Response, HubError> {
    let body = json_body(body)?;
    let payload = decode(&body.payload, MAX_PAYLOAD_BYTES, "invalid payload")?;
    if payload.is_empty() {
        return Err(HubError::BadRequest("invalid payload"));
    }
    let library = auth.library();
    let account = match auth {
        Auth::Library(_) => None,
        Auth::Device(device) => {
            let has_password = state
                .db(move |conn| match store::bundle(conn, device.account) {
                    Ok(_) => Ok(true),
                    Err(HubError::NotFound) => Ok(false),
                    Err(e) => Err(e),
                })
                .await?;
            if has_password {
                let login_key = (body.login_key.as_deref())
                    .ok_or(HubError::BadRequest("the current password is asked"))?;
                confirm(&state, device, login_key).await?;
            }
            Some(device.account)
        }
    };
    let now = state.now();
    let secret = state
        .db(move |conn| {
            let account = match account {
                Some(account) => account,
                None => store::owner_account(conn, library)?,
            };
            store::create_pairing(conn, account, &payload, now)
        })
        .await?;
    tracing::info!(
        library,
        by_device = account.is_some(),
        "pairing secret created"
    );
    let body = json!({ "secret": secret.as_str(), "expires_at": now + store::PAIRING_TTL });
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// `GET /api/pub`: the library's publications.
async fn publications(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = auth.library();
    let list = state
        .read(move |conn| store::publications(conn, library))
        .await?;
    let publications: Vec<_> = list
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id.to_string(),
                "created_at": p.created_at,
                "last_opened_at": p.last_opened_at,
                "bytes": p.bytes,
                "blobs": p.blobs,
                "shared": p.shared,
                "expires_at": p.expires_at,
            })
        })
        .collect();
    Ok(Json(json!({ "publications": publications })))
}

/// A publication id from the path; malformed ids are "not found".
fn publication_id(id: &str) -> Result<PublicationId, HubError> {
    id.parse().map_err(|_| HubError::NotFound)
}

/// A publication id and blob path from the path; malformed ones are "not found".
fn blob_address((id, blob): (String, String)) -> Result<(PublicationId, BlobPath), HubError> {
    let path = blob.parse().map_err(|_| HubError::NotFound)?;
    Ok((publication_id(&id)?, path))
}

/// The query of `PUT /api/pub/{id}/{blob}`.
#[derive(Debug, Default, Deserialize)]
struct PutBlobQuery {
    /// A copy shared with other libraries' people (V3 Phase 52) that stays this many
    /// days (at most `[lending] max_lent_copy_days`); the first blob sets it, every
    /// blob of the copy names it.
    share: Option<u32>,
}

/// Whether the plaintext header of the manifest `blob` names the audience scope (a
/// manifest without such a header is a members' one, as the hub took them before).
fn manifest_is_shared(blob: &[u8]) -> bool {
    Envelope::parse(blob)
        .ok()
        .and_then(|e| shelfgauge_core::publication::KeyHeader::decode(e.header).ok())
        .is_some_and(|header| header.is_audience())
}

/// `PUT /api/pub/{id}/{blob}`: stores a blob of the library's publication (the first
/// blob creates it); only the library's token publishes. The body must be a sealed
/// blob of a supported format version. With `?share=<days>` a copy shared with other
/// libraries' people (V3 Phase 52): refused while `[lending] outsiders` is off; its
/// manifest's header must name the audience scope (and a members' copy's the
/// library's), so a client cannot hide a shared copy among the members' ones.
async fn put_blob(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(address): Path<(String, String)>,
    query: Result<Query<PutBlobQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let (id, path) = blob_address(address)?;
    let Ok(Query(query)) = query else {
        return Err(HubError::BadRequest("invalid query"));
    };
    let lending = state.config().lending.clone();
    if query.share.is_some() && !lending.outsiders {
        return Err(HubError::SharingOff);
    }
    let share_days = query
        .share
        .map(|days| days.clamp(1, lending.max_lent_copy_days));
    let max = state.config().limits.max_blob_bytes;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > max) {
        return Err(HubError::TooLarge);
    }
    let body = match body {
        Ok(body) => body,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(HubError::TooLarge);
        }
        Err(_) => return Err(HubError::BadRequest("cannot read the body")),
    };
    if body.len() as u64 > max {
        return Err(HubError::TooLarge);
    }
    if Envelope::parse(&body).is_err() {
        return Err(HubError::BadRequest(
            "not a sealed blob of a supported format version",
        ));
    }
    if path == BlobPath::Manifest && manifest_is_shared(&body) != share_days.is_some() {
        return Err(HubError::BadRequest(
            "the manifest's key scope does not match the publication",
        ));
    }
    let quotas = store::QuotaRules::of(&state.config());
    let total = state.config().max_total_bytes();
    let now = state.now();
    let size = body.len() as u64;
    let shared = share_days.map(|days| now + i64::from(days) * 86_400);
    let reservation = state
        .db(move |conn| {
            store::reserve_scoped_blob(conn, library, &id, path, size, &quotas, total, now, shared)
        })
        .await?;
    if shared.is_some() && reservation.created() {
        state.count_outward(library, OutwardEvent::CopyShared);
    }
    if let Err(e) = state
        .files(move |blobs| blobs.write(&id, path, &body))
        .await
    {
        state
            .db(move |conn| store::release_blob(conn, reservation, path))
            .await?;
        return Err(e);
    }
    Ok(if reservation.replaced() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    })
}

/// `GET /api/pub/{id}/{blob}`: a blob of a publication of the token's library.
async fn get_blob(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(address): Path<(String, String)>,
) -> Result<Response, HubError> {
    let (id, path) = blob_address(address)?;
    let library = auth.library();
    let device = matches!(auth, Auth::Device(_));
    let now = state.now();
    let seen = state
        .read(move |conn| store::open_blob(conn, library, &id, path, now, device))
        .await?;
    state.hub().note_seen(seen);
    let data = state
        .files(move |blobs| blobs.read(&id, path))
        .await?
        .ok_or(HubError::NotFound)?;
    let headers = [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        ),
    ];
    Ok((headers, data).into_response())
}

/// `DELETE /api/pub/{id}`: deletes the library's publication with all its blobs (for
/// every member); only the library's token.
async fn delete_publication(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(id): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let id = publication_id(&id)?;
    state
        .db(move |conn| store::delete_publication(conn, library, &id))
        .await?;
    state.files(move |blobs| blobs.remove(&id)).await?;
    tracing::info!(library, "publication deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// The query of `GET /api/sync`.
#[derive(Debug, Deserialize)]
struct PullQuery {
    since: Option<i64>,
    limit: Option<u32>,
    /// Hold the answer up to this many seconds (at most [`WAIT_MAX`]) until the
    /// account changes after `since`.
    wait: Option<u32>,
}

/// A record as sent to clients.
#[derive(Debug, Serialize)]
struct RecordOut {
    kind: String,
    id: String,
    seq: i64,
    data: Option<String>,
    updated_at: i64,
    /// The hub's stamp of a letter (kind `mail`), to the account's devices only.
    #[serde(skip_serializing_if = "Option::is_none")]
    stamp: Option<serde_json::Value>,
}

/// A letter's stamp as a device pulls it.
fn stamp_json(stamp: &super::mail::Stamp) -> serde_json::Value {
    let mut out = json!({
        "letter": stamp.letter_id,
        "kind": stamp.kind,
        "sender": stamp.sender.to_string(),
        "library": stamp.library.to_string(),
        "address": stamp.address,
        "generation": stamp.generation,
        "public": stamp.public.map(|p| URL_SAFE_NO_PAD.encode(p)),
        "at": stamp.at,
    });
    if let Some(hub) = &stamp.hub {
        out["hub"] = json!(hub);
    }
    out
}

/// The account a sync request is for: a device's own, or for a library's token the
/// one named in [`ACCOUNT_HEADER`] (an account of that library).
async fn sync_account(state: &HubState, auth: Auth, headers: &HeaderMap) -> Result<i64, HubError> {
    match auth {
        Auth::Device(device) => Ok(device.account),
        Auth::Library(library) => {
            let id = (headers.get(ACCOUNT_HEADER))
                .and_then(|v| v.to_str().ok())
                .ok_or(HubError::BadRequest("the account header is missing"))?;
            let account = member(state, library, id).await?;
            tracing::Span::current().record("account", account);
            Ok(account)
        }
    }
}

/// The path of a catalog blob from the request (the members' catalog, or the
/// audience's under `a/`); an unknown one is "not found".
fn catalog_path(path: &str) -> Result<ScopedPath, HubError> {
    path.parse().map_err(|_| HubError::NotFound)
}

/// The headers of a catalog blob's answer.
fn catalog_blob_headers() -> [(header::HeaderName, HeaderValue); 2] {
    [
        (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        ),
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        ),
    ]
}

/// The answer to a conditional catalog read (Phase A, decision 10): `304` with the
/// `ETag` when the reader has the blob, else the blob with it. A thumbnail (`t/…`,
/// never rewritten under its id) may be kept a day; the rest is checked each time.
fn catalog_answer(read: store::CatalogRead, thumbnail: bool) -> Response {
    let cache = HeaderValue::from_static(if thumbnail {
        "private, max-age=86400"
    } else {
        "private, no-cache"
    });
    let (status, data, etag) = match read {
        store::CatalogRead::NotModified(etag) => (StatusCode::NOT_MODIFIED, None, etag),
        store::CatalogRead::Blob(data, etag) => (StatusCode::OK, Some(data), etag),
    };
    let mut response = match data {
        Some(data) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            )],
            data,
        )
            .into_response(),
        None => status.into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, cache);
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, etag);
    }
    response
}

/// The `If-None-Match` of a request, if any.
fn if_none_match(headers: &HeaderMap) -> Option<String> {
    (headers.get(header::IF_NONE_MATCH))
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// `GET /api/catalog`: the library's catalog blobs `[{path, size, updated_at}]`; only
/// the library's token.
async fn catalog_list(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let blobs = state
        .read(move |conn| store::catalog_blobs(conn, library))
        .await?;
    let list: Vec<_> = blobs
        .into_iter()
        .map(|b| json!({ "path": b.path, "size": b.size, "updated_at": b.updated_at }))
        .collect();
    Ok(Json(json!({ "blobs": list })))
}

/// `PUT /api/catalog/{path}`: stores a blob of the library's catalog (`index`,
/// `c/<n>`, `t/<cover id>`); only the library's token. The body must be a sealed blob
/// of a supported catalog format version, at most [`MAX_CATALOG_BLOB_BYTES`]; counted
/// in the library's bytes.
async fn put_catalog_blob(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(path): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let path = catalog_path(&path)?.to_string();
    let body = match body {
        Ok(body) => body,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Err(HubError::TooLarge);
        }
        Err(_) => return Err(HubError::BadRequest("cannot read the body")),
    };
    if body.len() > MAX_CATALOG_BLOB_BYTES {
        return Err(HubError::TooLarge);
    }
    if catalog::parse_envelope(&body).is_err() {
        return Err(HubError::BadRequest(
            "not a sealed catalog blob of a supported format version",
        ));
    }
    let quotas = store::QuotaRules::of(&state.config());
    let total = state.config().max_total_bytes();
    let now = state.now();
    let replaced = state
        .db(move |conn| store::put_catalog_blob(conn, library, &path, &body, &quotas, total, now))
        .await?;
    Ok(if replaced {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    })
}

/// `GET /api/catalog/{path}`: a blob of the catalog of the token's library (its own
/// token or a device of one of its accounts). The audience catalog (`a/…`) only to
/// the library's own token: its members have the Showcase (*strict for now*, V3
/// Phase 51), and people of other libraries read it with their read token
/// ([`audience_read`]).
async fn get_catalog_blob(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Result<Response, HubError> {
    let path = catalog_path(&path)?;
    if path.scope == Scope::Audience && matches!(auth, Auth::Device(_)) {
        return Err(HubError::NotFound);
    }
    let thumbnail = matches!(path.path, CatalogPath::Thumbnail(_));
    let path = path.to_string();
    let library = auth.library();
    let seen = if_none_match(&headers);
    let read = state
        .read(move |conn| store::catalog_blob_if(conn, library, &path, seen.as_deref()))
        .await?;
    Ok(catalog_answer(read, thumbnail))
}

/// `GET /api/audience/{path}` with `Authorization: Bearer <read token>` (V3 Phase 51):
/// the blob `a/<path>` of the audience catalog of the library that registered the
/// token, and of no other. An unknown token (never given, or deleted at **Remove
/// access**) is `401`; a suspended lending library `403`; at most `[lending]
/// reads_per_minute` per token. No device token goes with it: the read stands for the
/// grant alone. Logs the library's number only.
async fn audience_read(
    State(state): State<HubState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Result<Response, HubError> {
    // An outsider's read waits while the hub sheds load (Phase A).
    state.shed()?;
    let token = bearer(&headers).ok_or(HubError::Unauthorized)?;
    let hash: [u8; 32] = Sha256::digest(token.as_str().as_bytes()).into();
    let path: CatalogPath = path.parse().map_err(|_| HubError::NotFound)?;
    let thumbnail = matches!(path, CatalogPath::Thumbnail(_));
    let path = ScopedPath::audience(path).to_string();
    let seen = if_none_match(&headers);
    let library = state
        .read(move |conn| super::mailbox::read_token(conn, &hash))
        .await?;
    if let Err(wait) = state.0.audience_reads.begin(hash, Instant::now()) {
        tracing::debug!(
            library,
            "refused an audience read: the token's minute is used up"
        );
        let refused = HubError::RateLimited(wait).into_response();
        return Ok(operator::refused_for(refused, library, RefusedBy::Library));
    }
    let read = state
        .read(move |conn| store::catalog_blob_if(conn, library, &path, seen.as_deref()))
        .await?;
    state.count_outward(library, OutwardEvent::AudienceRead);
    let bytes = match &read {
        store::CatalogRead::Blob(data, _) => data.len(),
        store::CatalogRead::NotModified(_) => 0,
    };
    tracing::debug!(library, bytes, "audience catalog read");
    Ok(catalog_answer(read, thumbnail))
}

/// How long a browser remembers that it may read from here, in seconds.
const CORS_MAX_AGE: &str = "3600";

/// Middleware of the reads with a read token (V3 Phase 59): lets the reader app of another
/// hub read the answers in a browser (CORS), when this hub exchanges with that one
/// ([`HubState::admits_reader`]). Preflights and refusals are open to any hub's origin:
/// otherwise anybody without a token could ask with which hubs this one exchanges.
/// Nothing is sent with cookies: the token is in the header. The rest of the API answers
/// no other origin.
async fn let_other_hubs_read(
    State(state): State<HubState>,
    req: Request,
    next: Next,
) -> Result<Response, HubError> {
    let origin = req.headers().get(header::ORIGIN).cloned();
    let preflight = req.method() == Method::OPTIONS;
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    let refused = response.status().is_client_error() || response.status().is_server_error();
    let admitted = match origin.as_ref().and_then(|o| o.to_str().ok()) {
        Some(origin) if preflight || refused => state.is_hub_origin(origin),
        Some(origin) => state.admits_reader(origin).await?,
        None => false,
    };
    let headers = response.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = origin.filter(|_| admitted) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        let more = if preflight {
            [
                (
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    "authorization, if-none-match",
                ),
                (header::ACCESS_CONTROL_MAX_AGE, CORS_MAX_AGE),
            ]
            .as_slice()
        } else {
            [(header::ACCESS_CONTROL_EXPOSE_HEADERS, "etag, retry-after")].as_slice()
        };
        for (name, value) in more {
            headers.insert(name.clone(), HeaderValue::from_static(value));
        }
    }
    Ok(response)
}

/// `GET /api/lent/{id}/{blob}` (V3 Phase 52): a blob of a copy the library shares
/// with the people it granted access, with `Authorization: Bearer <read token>` alone
/// (as `/api/audience`). Only a shared copy of the token's own library, not past its
/// time; `403 sharing_off` while `[lending] outsiders` is off; `[lending]
/// book_reads_per_minute` per token. Logs the library number only.
async fn shared_read(
    State(state): State<HubState>,
    headers: HeaderMap,
    Path(address): Path<(String, String)>,
) -> Result<Response, HubError> {
    // An outsider's read waits while the hub sheds load (Phase A).
    state.shed()?;
    let token = bearer(&headers).ok_or(HubError::Unauthorized)?;
    let hash: [u8; 32] = Sha256::digest(token.as_str().as_bytes()).into();
    let (id, path) = blob_address(address)?;
    let library = state
        .read(move |conn| super::mailbox::read_token(conn, &hash))
        .await?;
    if !state.config().lending.outsiders {
        return Err(HubError::SharingOff);
    }
    if let Err(wait) = state.0.shared_reads.begin(hash, Instant::now()) {
        tracing::debug!(
            library,
            "refused a read of a shared copy: the token's minute is used up"
        );
        let refused = HubError::RateLimited(wait).into_response();
        return Ok(operator::refused_for(refused, library, RefusedBy::Library));
    }
    let now = state.now();
    state
        .read(move |conn| store::open_shared_blob(conn, library, &id, path, now))
        .await?;
    let data = state
        .files(move |blobs| blobs.read(&id, path))
        .await?
        .ok_or(HubError::NotFound)?;
    state.count_outward(library, OutwardEvent::SharedRead);
    tracing::debug!(library, bytes = data.len(), "shared copy read");
    Ok((catalog_blob_headers(), data).into_response())
}

/// `DELETE /api/catalog/{path}`: deletes a blob of the library's catalog (a thumbnail
/// of a book that left the Showcase, a chunk beyond the count); only the library's
/// token.
async fn delete_catalog_blob(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(path): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let path = catalog_path(&path)?.to_string();
    state
        .db(move |conn| store::delete_catalog_blob(conn, library, &path))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The query of `GET /api/library/pending`.
#[derive(Debug, Default, Deserialize)]
struct PendingQuery {
    /// `1`: the library lets its members see that its computer is online now.
    online: Option<String>,
    /// Hold the answer up to this many seconds (at most [`WAIT_MAX`]) while the
    /// answer's `mark` is still `seen`.
    wait: Option<u32>,
    /// The `mark` of the library's last answer.
    seen: Option<String>,
    /// `1`: the library's software reads letters (V3 Phase 53; the hub's schema V13).
    letters: Option<String>,
    /// `1`: it reads records of other hubs (V3 Phase 58.1; the hub's schema V21).
    remote: Option<String>,
}

/// The `mark` of a pending answer: the first 16 bytes of the SHA-256 of its
/// `(id, seq)` list and the mailbox's sequence number, as hex. It changes with every
/// request record pushed or answered and every change of the mailbox.
fn pending_mark(pending: &[(AccountId, i64)], mailbox: i64) -> String {
    let mut hash = Sha256::new();
    for (id, seq) in pending {
        hash.update(id.as_bytes());
        hash.update(seq.to_le_bytes());
    }
    hash.update(b"mailbox");
    hash.update(mailbox.to_le_bytes());
    hash.finalize()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `GET /api/library/pending?online=1&wait=25&seen=<mark>`: per account of the
/// library holding request records (`book_request`, `cover_request`), the highest
/// sequence number among them, and the mailbox's sequence number, as `{"accounts":
/// [{"id", "seq"}], "mailbox", "mark", "state"}`: the library's check, after which it syncs the
/// accounts whose number grew (see [`store::pending_requests`]) and pulls its mailbox
/// when its number grew. `state` is the mark of what `GET /api/library/state` says of
/// the operator's acts ([`operator::state_mark`], V3 Phase 56.2): the library asks for
/// the state when it moves. It neither ends a held call nor is part of `mark` (the
/// operator's commands run in another process); it is read when the call ends. With
/// `wait` and `seen` the hub holds the answer
/// while its `mark` is still `seen`, until a device of the library pushes a request
/// record or `wait` seconds pass; without them it answers at once.
/// With `online=1` the hub notes the time (in memory, to the minute) for the
/// library's devices (`library_online_at` in `GET /api/account`), also while the call
/// is held; without it, it forgets it. Only the library's token.
async fn pending(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    query: Result<Query<PendingQuery>, QueryRejection>,
) -> Result<Response, HubError> {
    let library = library_only(auth)?;
    let Query(query) = query.map_err(|_| HubError::BadRequest("invalid query"))?;
    let online = query.online.as_deref() == Some("1");
    state.set_online(library, online);
    if query.letters.as_deref() == Some("1") {
        state
            .db(move |conn| super::mail::mark_reads_letters(conn, library))
            .await?;
    }
    if query.remote.as_deref() == Some("1") {
        state
            .db(move |conn| super::mailbox::mark_takes_remote(conn, library))
            .await?;
    }
    let wait = held_secs(query.wait);
    // Taken before the read, so a request pushed after it wakes the call.
    let mut slot = (wait > 0 && query.seen.is_some())
        .then(|| state.0.held.hold(bucket(&auth), Topic::Requests(library)))
        .flatten();
    let topic = Topic::Requests(library);
    // Each read is remembered (Phase A): a re-poll whose mark is still the one last
    // read waits without reading first.
    let read = || async {
        let generation = state.0.held.generation(topic);
        let (pending, mailbox, library_state) = state
            .read(move |conn| {
                Ok((
                    store::pending_requests(conn, library)?,
                    super::mailbox::current_seq(conn, library)?,
                    operator::state_mark(conn, library)?,
                ))
            })
            .await?;
        let mark = pending_mark(&pending, mailbox);
        state
            .0
            .held
            .learn(topic, generation, Known::Mark(mark.clone()));
        Ok::<_, HubError>((pending, mailbox, mark, library_state))
    };
    let unchanged = slot.is_some()
        && (query.seen.as_ref())
            .is_some_and(|seen| state.0.held.known(topic) == Some(Known::Mark(seen.clone())));
    let mut answer = if unchanged { None } else { Some(read().await?) };
    let mut held = Duration::ZERO;
    if let Some(slot) = slot.as_mut()
        && (answer.as_ref()).is_none_or(|(_, _, mark, _)| query.seen.as_deref() == Some(mark))
    {
        let started = Instant::now();
        slot.wait(Duration::from_secs(wait.into())).await;
        held = started.elapsed();
        answer = Some(read().await?);
        state.set_online(library, online);
    }
    drop(slot);
    let (pending, mailbox, mark, library_state) = match answer {
        Some(answer) => answer,
        None => read().await?,
    };
    let accounts: Vec<_> = pending
        .into_iter()
        .map(|(id, seq)| json!({ "id": id.to_string(), "seq": seq }))
        .collect();
    Ok(held_response(
        json!({
            "accounts": accounts,
            "mailbox": mailbox,
            "mark": mark,
            "state": library_state,
        }),
        held,
    ))
}

/// `GET /api/sync?since=N&limit=M&wait=S`: the account's records changed after
/// `since`, in sequence order. `seq` is the cursor for the next pull: the last
/// record's when `more` is true, else the account's current sequence number. A device
/// also gets the account's last password change (`password_changed`). With `wait`,
/// an account without changes after `since` holds the answer until a push to it or
/// `wait` seconds pass.
async fn pull(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    query: Result<Query<PullQuery>, QueryRejection>,
) -> Result<Response, HubError> {
    let Query(query) = query.map_err(|_| HubError::BadRequest("invalid query"))?;
    let account = sync_account(&state, auth, &headers).await?;
    let since = query.since.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(SYNC_PAGE).clamp(1, SYNC_PAGE_MAX);
    let wait = held_secs(query.wait);
    let mut held = Duration::ZERO;
    if wait > 0
        && let Some(mut slot) = state.0.held.hold(bucket(&auth), Topic::Account(account))
    {
        // The sequence number last read (Phase A): a re-poll with nothing new waits
        // without reading first.
        let topic = Topic::Account(account);
        let current = match state.0.held.known(topic) {
            Some(Known::Seq(current)) => current,
            _ => {
                let generation = state.0.held.generation(topic);
                let current = state
                    .read(move |conn| store::current_seq(conn, account))
                    .await?;
                state.0.held.learn(topic, generation, Known::Seq(current));
                current
            }
        };
        if current <= since {
            let started = Instant::now();
            slot.wait(Duration::from_secs(wait.into())).await;
            held = started.elapsed();
        }
    }
    // The library's token never gets letters, nor their stamps (V3 Phase 53).
    let devices = matches!(auth, Auth::Device(_));
    let generation = state.0.held.generation(Topic::Account(account));
    let (records, more, current, changed, stamps) = state
        .read(move |conn| {
            let (records, more) = store::pull_records(conn, account, since, limit, devices)?;
            let mut stamps = HashMap::new();
            for r in records
                .iter()
                .filter(|r| r.kind == MAIL_KIND && r.data.is_some())
            {
                if let Some(stamp) = super::mail::stamp(conn, account, &r.id)? {
                    stamps.insert(r.id.clone(), stamp);
                }
            }
            Ok((
                records,
                more,
                store::current_seq(conn, account)?,
                store::password_change(conn, account)?,
                stamps,
            ))
        })
        .await?;
    (state.0.held).learn(Topic::Account(account), generation, Known::Seq(current));
    let seq = match records.last() {
        Some(last) if more => last.seq,
        _ => current.max(since),
    };
    let records: Vec<RecordOut> = records
        .into_iter()
        .map(|r| RecordOut {
            stamp: stamps
                .get(&r.id)
                .filter(|_| r.kind == MAIL_KIND)
                .map(stamp_json),
            kind: r.kind,
            id: r.id,
            seq: r.seq,
            data: r.data.as_deref().map(encode),
            updated_at: r.updated_at,
        })
        .collect();
    let mut body = json!({ "records": records, "seq": seq, "more": more });
    if let (Auth::Device(_), Some(changed)) = (auth, changed) {
        body["password_changed"] = json!({
            "at": changed.at,
            "via": changed.via,
            "device": changed.device,
        });
    }
    Ok(held_response(body, held))
}

/// The body of `POST /api/sync`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PushBody {
    records: Vec<RecordIn>,
}

/// A pushed record change; `data: null` deletes the record. With `base`, the newest
/// `seq` of the record the client has seen (0: none), it is applied only if the hub
/// holds nothing newer; without (a 0.27 client), in any case.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordIn {
    kind: String,
    id: String,
    data: Option<String>,
    #[serde(default)]
    base: Option<i64>,
}

/// Whether `id` is a valid record id: 1 to 128 characters of `A-Z a-z 0-9 _ -`.
pub(super) fn valid_record_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `POST /api/sync`: applies record changes of the account in order; answers their
/// sequence numbers (`null` for a record refused by its `base`: the hub holds a newer
/// version, to be pulled and merged first) and the last of them.
async fn push(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    headers: HeaderMap,
    body: Result<Json<PushBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let body = json_body(body)?;
    let account = sync_account(&state, auth, &headers).await?;
    let library = auth.library();
    // A device of a suspended account is refused by `require_token`; the library's own
    // token is refused here for that one account.
    if let Auth::Library(_) = auth
        && state
            .db(move |conn| store::account_suspended(conn, account))
            .await?
    {
        return Err(HubError::Suspended);
    }
    if body.records.len() > MAX_SYNC_RECORDS {
        return Err(HubError::TooLarge);
    }
    let by_library = matches!(auth, Auth::Library(_));
    let owner = state
        .db(move |conn| Ok(store::owner_account_opt(conn, library)? == Some(account)))
        .await?;
    let mut changes = Vec::with_capacity(body.records.len());
    for record in body.records {
        if !KINDS.contains(&record.kind.as_str()) {
            return Err(HubError::BadRequest("unknown record kind"));
        }
        if !may_write(&record.kind, by_library, owner, record.data.is_none()) {
            return Err(HubError::Forbidden(
                "this record kind is not written by this token",
            ));
        }
        if !valid_record_id(&record.id) {
            return Err(HubError::BadRequest("invalid record id"));
        }
        if record.base.is_some_and(|base| base < 0) {
            return Err(HubError::BadRequest("invalid record base"));
        }
        let data = record
            .data
            .as_deref()
            .map(|d| decode(d, MAX_RECORD_BYTES, "invalid record data"))
            .transpose()?;
        changes.push(RecordChange {
            kind: record.kind,
            id: record.id,
            data,
            base: record.base,
        });
    }
    let quotas = store::QuotaRules::of(&state.config());
    let total = state.config().max_total_bytes();
    let now = state.now();
    let count = changes.len();
    // A member asking: wakes the library's held check (its own answers need not).
    let asks = matches!(auth, Auth::Device(_))
        && (changes.iter()).any(|c| store::REQUEST_KINDS.contains(&c.kind.as_str()));
    let seqs = state
        .db(move |conn| store::push_records(conn, library, account, &changes, &quotas, total, now))
        .await?;
    let refused = seqs.iter().filter(|s| s.is_none()).count();
    let seq = seqs.iter().rev().find_map(|s| *s);
    tracing::debug!(account, count, refused, "records pushed");
    if count > 0 && seq.is_none() {
        // Nothing changed: nobody is woken.
        return Ok(Json(json!({ "seqs": seqs, "seq": seq })));
    }
    // After the commit: a woken call reads the change.
    state.0.held.signal(Topic::Account(account));
    if asks {
        state.0.held.signal(Topic::Requests(library));
    } else if matches!(auth, Auth::Library(_)) {
        // The library's own answers change its pending mark: its next check reads it.
        state.0.held.forget(Topic::Requests(library));
    }
    Ok(Json(json!({ "seqs": seqs, "seq": seq })))
}

/// A SHA-256 hash sent as base64url (a reply or read token's).
pub(super) fn token_hash(text: &str) -> Result<[u8; 32], HubError> {
    decode(text, 32, "invalid token hash")?
        .try_into()
        .map_err(|_| HubError::BadRequest("invalid token hash"))
}

/// The body of `POST /api/mailbox`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailboxBody {
    /// The library's public id (from the lookup).
    library: String,
    kind: String,
    id: String,
    data: String,
    /// The SHA-256 of the reply token given with the record (base64url).
    reply: Option<String>,
    /// The library's hub, when it is another one (V3 Phase 58.1).
    hub: Option<String>,
}

/// The other hub a body names; `None` for this one.
fn other_hub(state: &HubState, hub: Option<&str>) -> Result<Option<String>, HubError> {
    let own = state.config().network_name();
    match hub {
        None => Ok(None),
        Some(hub) if own.as_deref() == Some(hub) => Ok(None),
        Some(_) if own.is_none() => Err(HubError::OtherHub),
        Some(hub) if super::network::hub_name(hub).as_deref() == Some(hub) => {
            Ok(Some(hub.to_owned()))
        }
        Some(_) => Err(HubError::NoSuchAddress),
    }
}

/// `POST /api/mailbox` (a signed-in device only): writes a sealed record into another
/// library's mailbox, stamped with the device's account; answers `{seq, expires_at}`.
/// A resend of the same `(library, id)` answers the record kept and writes nothing.
/// Refused: an unknown or suspended library (`no_such_address`), one's own
/// (`own_library`), one without keys (`no_keys`), a record sealed to keys that are not
/// its current ones (`stale_keys`), a sender's library in probation (`probation`), a
/// blocked sender (`blocked`), an access request to a library that takes none (its
/// card is not `on_request`, it has none, or it is in probation: `closed`), a second open access request (`request_open`), a full
/// mailbox (`mailbox_full`), and per sender `[lending] access_requests_per_day` new
/// records. Logs nothing about the library written to.
///
/// With `hub` the library is another hub's (V3 Phase 58.1): this hub passes the record on
/// and answers `{expires_at}`, with `handled: true` for a record sent before that the
/// library handled since. `peer_unreachable` means *unknown*: the same record may be sent
/// again.
async fn mailbox_write(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailboxBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    if !shelfgauge_core::mailbox::KINDS.contains(&body.kind.as_str()) {
        return Err(HubError::BadRequest("not a kind of the mailbox"));
    }
    if !shelfgauge_core::mailbox::valid_record_id(&body.id) {
        return Err(HubError::BadRequest("invalid record id"));
    }
    let config = state.config();
    let max = config.lending.max_record_bytes as usize;
    let data = decode(&body.data, max, "invalid record data")?;
    let reply = body.reply.as_deref().map(token_hash).transpose()?;
    let record = super::mailbox::NewRecord {
        library: body.library.parse().map_err(|_| HubError::NoSuchAddress)?,
        kind: body.kind,
        id: body.id,
        data,
        reply,
    };
    let other = other_hub(&state, body.hub.as_deref())?;
    let account = device.account;
    let book = record.kind == shelfgauge_core::mailbox::BOOK_REQUEST;
    if book && record.reply.is_some() {
        return Err(HubError::BadRequest(
            "a book request goes with no reply token",
        ));
    }
    if let Some(hub) = other {
        let person = super::remote::Person {
            account,
            library: device.library,
        };
        return (state.mailbox_elsewhere(person, &hub, record).await).map(Json);
    }
    // A resend is answered also after the day's new records are used up.
    let limited = state.0.access_requests.check(account, Instant::now()).err();
    let library = device.library;
    let now = state.now();
    let new_allowed = limited.is_none();
    let writer = super::mailbox::Writer::Here { account, library };
    let request = record.kind == shelfgauge_core::mailbox::ACCESS_REQUEST;
    let written = state
        .db(move |conn| {
            store::check_mail_pause(conn, now)?;
            super::mailbox::write(conn, &writer, &record, new_allowed, &config, now)
        })
        .await
        .map_err(|e| match (e, limited) {
            (HubError::RateLimited(_), Some(wait)) => {
                tracing::debug!("refused a mailbox record: the day's requests are used up");
                HubError::RateLimited(wait)
            }
            (e, _) => e,
        })?;
    if written.new {
        state.0.access_requests.count(account);
        state.0.held.signal(Topic::Requests(written.library));
        if request {
            state.count_outward(library, OutwardEvent::RequestSent);
        }
        state.count_outward(written.library, OutwardEvent::MailboxReceived);
    }
    tracing::debug!("mailbox record written");
    Ok(Json(
        json!({ "seq": written.seq, "expires_at": written.expires_at }),
    ))
}

/// The body of `POST /api/mail`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailBody {
    /// The recipient's public id (hex, from the lookup): an account's, or a library's
    /// with `library: true`.
    to: String,
    #[serde(default)]
    library: bool,
    /// The letter's client-made id.
    id: String,
    /// The recipient key's generation it is sealed to.
    generation: u32,
    /// The generation of the sender's own mail key it is sealed with: must be the one
    /// the hub holds (`stale_sender_key` otherwise), since the hub stamps that key.
    from_generation: u32,
    /// The sealed letter (base64url).
    data: String,
    /// The recipient's hub, when it is another one (V3 Phase 58.2).
    hub: Option<String>,
}

/// The mail key of `account`, if it is the one of `generation`: the hub stamps the key it
/// holds, and a letter sealed with another would not open.
pub(super) fn sender_key(
    conn: &rusqlite::Connection,
    account: i64,
    generation: u32,
) -> Result<super::mail::MailKey, HubError> {
    match super::mail::key_of(conn, account)? {
        Some(held) if held.generation == generation => Ok(held),
        Some(_) => Err(HubError::StaleSenderKey),
        None => Err(HubError::NoMailKey),
    }
}

/// The sender's budget of the day for one more letter, and `Err` with the wait when it
/// is spent (the account's, then its library's).
fn mail_budget(state: &HubState, account: i64, library: i64) -> (bool, Option<Duration>) {
    let now = Instant::now();
    let account_wait = state.0.letters.check(account, now).err();
    let library_wait = state.0.library_letters.check(library, now).err();
    let wait = account_wait.or(library_wait);
    (wait.is_none(), wait)
}

/// `POST /api/mail` (a signed-in device only, V3 Phase 53): delivers a sealed letter to
/// a person of this hub, or into a library's mailbox (a letter to the library, which
/// replies within `[mail] library_reply_days`); answers the delivered receipt
/// `{delivered_at}`. A resend of the same id writes nothing. Logs the sender's library
/// number only, never the recipient.
///
/// With `hub` the recipient is another hub's (V3 Phase 58.2): this hub passes the letter
/// on, and `peer_unreachable` means *unknown*: the same letter may be sent again.
async fn mail_write(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    if !shelfgauge_core::mail::valid_letter_id(&body.id) {
        return Err(HubError::BadRequest("invalid letter id"));
    }
    let config = state.config();
    let data = decode(
        &body.data,
        config.mail.max_letter_bytes as usize,
        "invalid letter",
    )?;
    let to: AccountId = body.to.parse().map_err(|_| HubError::NoSuchAddress)?;
    let (account, library) = (device.account, device.library);
    let from_generation = body.from_generation;
    let (letter_left, wait) = mail_budget(&state, account, library);
    let new_contact_left = state
        .0
        .new_correspondents
        .check(account, Instant::now())
        .is_ok();
    let now = state.now();
    let limited = |e: HubError| match (e, wait) {
        (HubError::MailLimit(_) | HubError::RateLimited(_), Some(wait)) => {
            HubError::MailLimit(wait)
        }
        (HubError::MailLimit(_), None) => HubError::MailLimit(Duration::from_secs(DAY_SECS)),
        (e, _) => e,
    };
    let budget = super::mail::Budget {
        letter: letter_left,
        new_correspondent: new_contact_left,
    };
    let no_more = |e: HubError| match e {
        HubError::MailLimit(wait) if letter_left && wait.is_zero() => HubError::MailLimit(
            (state
                .0
                .new_correspondents
                .check(account, Instant::now())
                .err())
            .unwrap_or(Duration::from_secs(DAY_SECS)),
        ),
        // Another hub said how long.
        HubError::MailLimit(_) if letter_left => e,
        e => limited(e),
    };
    if let Some(hub) = other_hub(&state, body.hub.as_deref())? {
        let person = super::remote::Person { account, library };
        let letter = super::remote::Letter {
            to,
            id: body.id,
            generation: body.generation,
            from_generation,
            data,
        };
        let taken = state
            .letter_elsewhere(person, &hub, body.library, letter, budget)
            .await
            .map_err(no_more)?;
        if taken.new {
            state.0.letters.count(account);
            state.0.library_letters.count(library);
            state.count_outward(library, OutwardEvent::LetterSent);
        }
        if taken.new_correspondent {
            state.0.new_correspondents.count(account);
        }
        tracing::debug!(library, "letter sent to another hub");
        return Ok(Json(json!({ "delivered_at": taken.at })));
    }
    if body.library {
        if data.len()
            > config
                .lending
                .max_record_bytes
                .max(config.mail.max_letter_bytes) as usize
        {
            return Err(HubError::TooLarge);
        }
        let record = super::mailbox::NewRecord {
            library: to,
            kind: super::mail::LETTER_KIND.into(),
            id: body.id,
            data,
            reply: None,
        };
        let writer = super::mailbox::Writer::Here { account, library };
        let written = state
            .db(move |conn| {
                store::check_mail_pause(conn, now)?;
                sender_key(conn, account, from_generation)?;
                super::mailbox::write(conn, &writer, &record, letter_left, &config, now)
            })
            .await
            .map_err(limited)?;
        if written.new {
            state.0.letters.count(account);
            state.0.library_letters.count(library);
            state.0.held.signal(Topic::Requests(written.library));
            state.count_outward(library, OutwardEvent::LetterSent);
            state.count_outward(written.library, OutwardEvent::MailboxReceived);
        }
        tracing::debug!(library, "letter to a library written");
        return Ok(Json(json!({ "delivered_at": now })));
    }
    let (id, generation) = (body.id, body.generation);
    let delivered = state
        .db(move |conn| {
            store::check_mail_pause(conn, now)?;
            sender_key(conn, account, from_generation)?;
            let sender = store_person(conn, account)?;
            let recipient = super::mail::person_by_id(conn, &to)?.ok_or(HubError::NoSuchAddress)?;
            super::mail::deliver(
                conn,
                &super::mail::Sender::Person(sender),
                &recipient,
                &id,
                generation,
                data,
                budget,
                &config,
                now,
            )
        })
        .await
        .map_err(no_more)?;
    if delivered.new {
        state.0.letters.count(account);
        state.0.library_letters.count(library);
        if delivered.new_correspondent {
            state.0.new_correspondents.count(account);
        }
        state.0.held.signal(Topic::Account(delivered.account));
        state.count_outward(library, OutwardEvent::LetterSent);
    }
    tracing::debug!(library, "letter delivered");
    Ok(Json(json!({ "delivered_at": delivered.at })))
}

/// Seconds per day, for a wait when the day's counter cannot tell one.
const DAY_SECS: u64 = 86_400;

/// The device's own account as a sender of letters.
pub(super) fn store_person(
    conn: &rusqlite::Connection,
    account: i64,
) -> Result<super::mail::Person, HubError> {
    let id: [u8; 16] = conn.query_row(
        "SELECT public_id FROM accounts WHERE id = ?1",
        [account],
        |r| r.get(0),
    )?;
    super::mail::person_by_id(conn, &AccountId::new(id))?.ok_or(HubError::Suspended)
}

/// One copy of a group letter in `POST /api/mail/group`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupCopy {
    /// The member's public id (hex), from the group's list.
    to: String,
    /// The member's key generation the copy is sealed to.
    generation: u32,
    /// The member's pass (base64url), worked out from the group's secret.
    pass: String,
    /// The sealed copy (base64url).
    data: String,
}

/// The body of `POST /api/mail/group`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupBody {
    /// The letter's client-made id, the same in every copy.
    id: String,
    /// The generation of the sender's own mail key the copies are sealed with.
    from_generation: u32,
    /// A copy per member, at most `[mail] group_members` − 1.
    copies: Vec<GroupCopy>,
}

/// `POST /api/mail/group` (a signed-in device only, V3 Phase 53.1): a group letter, a
/// copy per member, each delivered by the member's pass alone
/// ([`super::mail::deliver_by_pass`]); answers `{copies: [{to, delivered_at} |
/// {to, error, message}]}` in the order given, so one refused copy leaves the others
/// delivered. The request counts as one letter of the day for the sender and its
/// library, however many copies it has, and as one refusal when a limit refused any of
/// them (the first such code). A resend writes nothing twice. Logs the
/// sender's library number and the counts only, never a member, a pass or the id.
async fn mail_group(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<GroupBody>, JsonRejection>,
) -> Result<Response, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    if !shelfgauge_core::mail::valid_letter_id(&body.id) {
        return Err(HubError::BadRequest("invalid letter id"));
    }
    let config = state.config();
    let max_copies = config.mail.group_members.saturating_sub(1) as usize;
    if body.copies.is_empty() || body.copies.len() > max_copies {
        return Err(HubError::BadRequest("too many or no copies"));
    }
    let mut copies: Vec<(AccountId, u32, [u8; 32], Vec<u8>)> =
        Vec::with_capacity(body.copies.len());
    for copy in body.copies {
        let to: AccountId = copy
            .to
            .parse()
            .map_err(|_| HubError::BadRequest("invalid member"))?;
        if copies.iter().any(|(t, ..)| *t == to) {
            return Err(HubError::BadRequest("a member twice"));
        }
        if !shelfgauge_core::group::valid_pass_text(&copy.pass) {
            return Err(HubError::BadRequest("invalid pass"));
        }
        let data = decode(
            &copy.data,
            config.mail.max_letter_bytes as usize,
            "invalid letter",
        )?;
        let hash = shelfgauge_core::group::pass_hash(&copy.pass);
        copies.push((to, copy.generation, hash, data));
    }
    let (account, library) = (device.account, device.library);
    let (from_generation, id) = (body.from_generation, body.id);
    let (letter_left, wait) = mail_budget(&state, account, library);
    let now = state.now();
    let count = copies.len();
    let results = state
        .db(move |conn| {
            store::check_mail_pause(conn, now)?;
            match super::mail::key_of(conn, account)? {
                Some(held) if held.generation == from_generation => {}
                Some(_) => return Err(HubError::StaleSenderKey),
                None => return Err(HubError::NoMailKey),
            }
            let sender = store_person(conn, account)?;
            let mut results = Vec::with_capacity(copies.len());
            for (to, generation, hash, data) in copies {
                let delivered = match super::mail::person_by_id(conn, &to)? {
                    Some(recipient) => super::mail::deliver_by_pass(
                        conn,
                        &sender,
                        &recipient,
                        &hash,
                        &id,
                        generation,
                        data,
                        letter_left,
                        &config,
                        now,
                    ),
                    None => Err(HubError::NoSuchAddress),
                };
                match delivered {
                    Err(e) if e.status_and_code().0 == StatusCode::INTERNAL_SERVER_ERROR => {
                        return Err(e);
                    }
                    other => results.push((to, other)),
                }
            }
            Ok(results)
        })
        .await?;
    let mut new = 0;
    let mut refused = None;
    let mut answers = Vec::with_capacity(results.len());
    for (to, result) in results {
        answers.push(match result {
            Ok(delivered) => {
                if delivered.new {
                    new += 1;
                    state.0.held.signal(Topic::Account(delivered.account));
                }
                json!({ "to": to.to_string(), "delivered_at": delivered.at })
            }
            Err(e) => {
                let e = match (e, wait) {
                    (HubError::MailLimit(_), Some(wait)) => HubError::MailLimit(wait),
                    (HubError::MailLimit(_), None) => {
                        HubError::MailLimit(Duration::from_secs(DAY_SECS))
                    }
                    (e, _) => e,
                };
                let code = e.status_and_code().1;
                refused = refused.or_else(|| operator::Refused::by_limit(code));
                json!({ "to": to.to_string(), "error": code, "message": e.to_string() })
            }
        });
    }
    if new > 0 {
        state.0.letters.count(account);
        state.0.library_letters.count(library);
        state.count_outward(library, OutwardEvent::LetterSent);
    }
    tracing::debug!(
        library,
        copies = count,
        delivered = new,
        "group letter delivered"
    );
    let mut response = Json(json!({ "copies": answers })).into_response();
    if let Some(refused) = refused {
        // The answer is `200`, so the refusal is marked here for the counters.
        response.extensions_mut().insert(refused);
    }
    Ok(response)
}

/// The body of `POST /api/mail/pass` and `POST /api/mail/pass/revoke`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PassBody {
    /// The pass (base64url), as the device worked it out from the group's secret.
    pass: String,
}

fn pass_hash_of(body: &PassBody) -> Result<[u8; 32], HubError> {
    if !shelfgauge_core::group::valid_pass_text(&body.pass) {
        return Err(HubError::BadRequest("invalid pass"));
    }
    Ok(shelfgauge_core::group::pass_hash(&body.pass))
}

/// `POST /api/mail/pass` (a signed-in device, V3 Phase 53.1): registers a pass at
/// **Join**; the hub keeps its SHA-256 only. At most `[mail] groups_per_account`
/// (`quota_exceeded` beyond). Answers `{passes}`, how many the account holds.
async fn mail_pass(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<PassBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let hash = pass_hash_of(&json_body(body)?)?;
    let account = device.account;
    let max = state.config().mail.groups_per_account;
    let now = state.now();
    let passes = state
        .db(move |conn| {
            super::mail::add_pass(conn, account, &hash, max, now)?;
            super::mail::passes_of(conn, account)
        })
        .await?;
    tracing::debug!("pass registered");
    Ok(Json(json!({ "passes": passes })))
}

/// `POST /api/mail/pass/revoke` (a signed-in device, V3 Phase 53.1): revokes a pass
/// at **Leave**; revoking one not held changes nothing. Answers `{passes}`.
async fn mail_pass_revoke(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<PassBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let hash = pass_hash_of(&json_body(body)?)?;
    let account = device.account;
    let passes = state
        .db(move |conn| {
            super::mail::revoke_pass(conn, account, &hash)?;
            super::mail::passes_of(conn, account)
        })
        .await?;
    tracing::debug!("pass revoked");
    Ok(Json(json!({ "passes": passes })))
}

/// The body of `POST /api/library/mail`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryReplyBody {
    /// The person's public id (hex), as the mailbox stamped their letter.
    to: String,
    /// The id of their letter in the library's mailbox this one answers.
    in_reply_to: String,
    /// The reply's client-made id.
    id: String,
    /// The person's mail key generation it is sealed to.
    generation: u32,
    /// The generation of the library's keys it is sealed with: must be its current
    /// one on the hub (`stale_sender_key` otherwise).
    from_generation: u32,
    /// The sealed reply (base64url).
    data: String,
    /// The person's hub, when it is another one (V3 Phase 58.2).
    hub: Option<String>,
}

/// `POST /api/library/mail` (the library's token only, V3 Phase 53, S28): the
/// library's reply to a letter in its mailbox, sealed with its mail key to the person
/// who wrote it, only while the hub's reply allowance for that letter lasts
/// (`no_reply_allowance` otherwise); counted in the library's letters of the day.
async fn library_mail_reply(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<LibraryReplyBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    if !shelfgauge_core::mailbox::valid_record_id(&body.in_reply_to) {
        return Err(HubError::BadRequest("invalid letter id"));
    }
    let letter = LibraryLetter {
        to: body.to,
        in_reply_to: Some(body.in_reply_to),
        id: body.id,
        generation: body.generation,
        from_generation: body.from_generation,
        data: body.data,
        hub: body.hub,
    };
    deliver_library_letter(state, library, letter).await
}

/// The body of `POST /api/library/mail/auto`: as [`LibraryReplyBody`], answering no
/// letter.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryAutoBody {
    to: String,
    id: String,
    generation: u32,
    from_generation: u32,
    data: String,
    hub: Option<String>,
}

/// `POST /api/library/mail/auto` (the library's token only, V3 Phase 55): an automatic
/// letter of the library, only to an account that wrote to it or whose reply token it
/// holds ([`super::mail::may_write_auto`]; `no_reply_allowance` otherwise); counted as
/// its replies are. Whether a program wrote it the hub cannot see: the mark is inside.
async fn library_mail_auto(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<LibraryAutoBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let body = json_body(body)?;
    let letter = LibraryLetter {
        to: body.to,
        in_reply_to: None,
        id: body.id,
        generation: body.generation,
        from_generation: body.from_generation,
        data: body.data,
        hub: body.hub,
    };
    deliver_library_letter(state, library, letter).await
}

/// A letter from a library's address: its reply to the mailbox letter `in_reply_to`,
/// or an automatic one (`None`).
struct LibraryLetter {
    to: String,
    in_reply_to: Option<String>,
    id: String,
    generation: u32,
    from_generation: u32,
    data: String,
    hub: Option<String>,
}

/// A library as the sender of a letter.
pub(super) struct LibrarySender {
    pub public_id: AccountId,
    pub handle: String,
    /// Its current mail key.
    pub key: super::mail::MailKey,
}

/// `library` as the sender of a letter sealed with its key of `from_generation`, which
/// must be its current one.
pub(super) fn library_sender(
    conn: &rusqlite::Connection,
    library: i64,
    from_generation: u32,
) -> Result<LibrarySender, HubError> {
    let (public_id, handle): ([u8; 16], String) = conn.query_row(
        "SELECT public_id, handle FROM libraries WHERE id = ?1",
        [library],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let keys = super::library_keys::current(conn, library)?.ok_or(HubError::NoKeys)?;
    if keys.generation != from_generation {
        return Err(HubError::StaleSenderKey);
    }
    Ok(LibrarySender {
        public_id: AccountId::new(public_id),
        handle,
        key: super::mail::MailKey {
            generation: keys.generation,
            public: keys.mail.0,
        },
    })
}

/// The other hub that a library's call about a person names; the failure is about that
/// person only.
fn person_hub(state: &HubState, hub: Option<&str>) -> Result<Option<String>, HubError> {
    other_hub(state, hub).map_err(|_| HubError::PeerRefused)
}

/// Delivers `letter` of `library` if it may write to the recipient.
async fn deliver_library_letter(
    state: HubState,
    library: i64,
    letter: LibraryLetter,
) -> Result<Json<serde_json::Value>, HubError> {
    if !shelfgauge_core::mail::valid_letter_id(&letter.id) {
        return Err(HubError::BadRequest("invalid letter id"));
    }
    let config = state.config();
    let data = decode(
        &letter.data,
        config.mail.max_letter_bytes as usize,
        "invalid letter",
    )?;
    let to: AccountId = letter.to.parse().map_err(|_| HubError::NoSuchAddress)?;
    let wait = state.0.library_letters.check(library, Instant::now()).err();
    let now = state.now();
    let budget = super::mail::Budget {
        letter: wait.is_none(),
        new_correspondent: true,
    };
    let auto = letter.in_reply_to.is_none();
    let event = if auto {
        OutwardEvent::LetterAutomatic
    } else {
        OutwardEvent::LetterReplied
    };
    let full = |e: HubError| match (e, wait) {
        (HubError::MailLimit(_), Some(wait)) => HubError::MailLimit(wait),
        (e, _) => e,
    };
    if let Some(hub) = person_hub(&state, letter.hub.as_deref())? {
        let out = super::remote::Letter {
            to,
            id: letter.id,
            generation: letter.generation,
            from_generation: letter.from_generation,
            data,
        };
        let taken = state
            .library_letter_elsewhere(library, &hub, out, letter.in_reply_to, wait.is_none())
            .await
            .map_err(full)?;
        if taken.new {
            state.0.library_letters.count(library);
            state.count_outward(library, event);
        }
        tracing::debug!(library, auto, "library letter sent to another hub");
        return Ok(Json(json!({ "delivered_at": taken.at })));
    }
    let (id, in_reply_to, generation) = (letter.id, letter.in_reply_to, letter.generation);
    let from_generation = letter.from_generation;
    let delivered = state
        .db(move |conn| {
            store::check_mail_pause(conn, now)?;
            let recipient = super::mail::person_by_id(conn, &to)?.ok_or(HubError::NoSuchAddress)?;
            let account = Party::Here(recipient.account);
            let allowed = match &in_reply_to {
                Some(record) => super::mail::may_reply(conn, library, account, record, now)?,
                None => super::mail::may_write_auto(conn, library, account, now)?,
            };
            if !allowed {
                return Err(HubError::NoReplyAllowance);
            }
            let from = library_sender(conn, library, from_generation)?;
            let sender = super::mail::Sender::Library {
                id: library,
                public_id: from.public_id,
                handle: from.handle,
                generation: from.key.generation,
                public: from.key.public,
            };
            super::mail::deliver(
                conn, &sender, &recipient, &id, generation, data, budget, &config, now,
            )
        })
        .await
        .map_err(full)?;
    if delivered.new {
        state.0.library_letters.count(library);
        state.0.held.signal(Topic::Account(delivered.account));
        state.count_outward(library, event);
    }
    tracing::debug!(library, auto, "library reply delivered");
    Ok(Json(json!({ "delivered_at": delivered.at })))
}

/// `GET /api/library/mail/key/{account}?hub=<name>` (the library's token only, V3 Phase 53): the
/// current mail key of a person the library may write to
/// ([`super::mail::may_write_auto`]): for an automatic letter (V3 Phase 55), or after a
/// reply was refused for a changed key; `404` otherwise. `hub` is the person's, when it is
/// another one.
async fn library_mail_key(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(account): Path<String>,
    Query(query): Query<BlockQuery>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let id: AccountId = account.parse().map_err(|_| HubError::NotFound)?;
    let now = state.now();
    let key = match person_hub(&state, query.hub.as_deref())? {
        Some(hub) => state.library_key_elsewhere(library, &hub, id).await?,
        None => {
            state
                .read(move |conn| {
                    let person = super::mail::person_by_id(conn, &id)?.ok_or(HubError::NotFound)?;
                    let account = Party::Here(person.account);
                    if !super::mail::may_write_auto(conn, library, account, now)? {
                        return Err(HubError::NotFound);
                    }
                    super::mail::key_of(conn, person.account)?.ok_or(HubError::NoMailKey)
                })
                .await?
        }
    };
    Ok(Json(json!({
        "generation": key.generation,
        "public": URL_SAFE_NO_PAD.encode(key.public),
    })))
}

/// The body of `PUT /api/mail/key`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailKeyBody {
    generation: u32,
    /// The X25519 public key (base64url).
    public: String,
}

/// `PUT /api/mail/key` (a signed-in device, V3 Phase 53): the account's public mail key
/// of a personal key generation; only a higher generation replaces the one held.
async fn put_mail_key(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailKeyBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let public: [u8; 32] = decode(&body.public, 32, "invalid key")?
        .try_into()
        .map_err(|_| HubError::BadRequest("invalid key"))?;
    let key = super::mail::MailKey {
        generation: body.generation,
        public,
    };
    let now = state.now();
    let account = device.account;
    state
        .db(move |conn| super::mail::put_key(conn, account, &key, now))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/mail/settings` (a signed-in device): who may write to the account, the
/// accounts it allows and blocks (with their current addresses).
async fn mail_settings(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let account = device.account;
    let settings = state
        .read(move |conn| super::mail::settings(conn, account))
        .await?;
    let list = |l: &[super::mail::Listed]| {
        l.iter()
            .map(|a| {
                let mut out = json!({ "account": a.account.to_string(), "address": a.address });
                if let Some(hub) = &a.hub {
                    out["hub"] = json!(hub);
                }
                out
            })
            .collect::<Vec<_>>()
    };
    let config = state.config();
    Ok(Json(json!({
        "mail_from": settings.mail_from,
        "allowed": list(&settings.allowed),
        "blocked": list(&settings.blocked),
        "max_allowed": config.mail.max_allowed,
        "max_blocks": config.mail.max_blocks,
        "passes": settings.passes,
        "max_letter_bytes": config.mail.max_letter_bytes,
        "group_members": config.mail.group_members,
        "groups_per_account": config.mail.groups_per_account,
    })))
}

/// The body of `PUT /api/mail/settings`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailSettingsBody {
    mail_from: String,
}

/// `PUT /api/mail/settings` (a signed-in device): `mail_from` `library` or `contacts`.
async fn set_mail_settings(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailSettingsBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let account = device.account;
    state
        .db(move |conn| super::mail::set_mail_from(conn, account, &body.mail_from))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The body of the allow and block routes: an account by its public id (hex).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailAccountBody {
    account: String,
    /// Its hub, when it is another one (V3 Phase 58.2).
    hub: Option<String>,
}

/// Lets the account in `body` write to `device`'s (`allow`), or blocks it. One of another
/// hub that this hub does not know is asked for there: only their hub says who they are.
async fn mail_rule(
    state: &HubState,
    device: DeviceAuth,
    body: MailAccountBody,
    allow: bool,
) -> Result<(), HubError> {
    let id: AccountId = body.account.parse().map_err(|_| HubError::NoSuchAddress)?;
    let (config, now, account) = (state.config(), state.now(), device.account);
    let rule = move |conn: &mut rusqlite::Connection, other| {
        if allow {
            super::mail::allow(conn, account, other, &config, now)
        } else {
            super::mail::block(conn, account, other, &config, now)
        }
    };
    let Some(hub) = other_hub(state, body.hub.as_deref())? else {
        return state
            .db(move |conn| {
                let other = super::mail::person_by_id(conn, &id)?.ok_or(HubError::NoSuchAddress)?;
                rule(conn, Party::Here(other.account))
            })
            .await;
    };
    let (name, known_rule) = (hub.clone(), rule.clone());
    let known = state
        .db(move |conn| {
            let other = super::mail::known_elsewhere(conn, account, &name, &id, now)?;
            other.map(|other| known_rule(conn, other)).transpose()
        })
        .await?;
    if known.is_some() {
        return Ok(());
    }
    let wanted = super::remote::PersonOp::Account(id.to_string());
    let found = person_elsewhere(state, device, &hub, wanted).await?;
    state
        .db(move |conn| {
            let other = super::mailbox::note_remote(conn, &found, now)?;
            rule(conn, other)
        })
        .await
}

/// Takes the account in `body` off a list of `device`'s with `take`; one not known is on
/// none.
async fn mail_unrule(
    state: &HubState,
    device: DeviceAuth,
    body: MailAccountBody,
    take: fn(&rusqlite::Connection, i64, Party) -> Result<bool, HubError>,
) -> Result<(), HubError> {
    let id: AccountId = body.account.parse().map_err(|_| HubError::NoSuchAddress)?;
    let own = state.config().network_name();
    let hub = body.hub.filter(|hub| own.as_ref() != Some(hub));
    let account = device.account;
    state
        .db(
            move |conn| match super::mailbox::party(conn, &id, hub.as_deref()) {
                Ok(other) => take(conn, account, other).map(|_| ()),
                Err(HubError::NotFound) => Ok(()),
                Err(e) => Err(e),
            },
        )
        .await
}

/// `POST /api/mail/allow` (a signed-in device): **Allow letters from** an account (in
/// `contacts` mode); lifts a block of it.
async fn mail_allow(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailAccountBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    mail_rule(&state, device, json_body(body)?, true).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/mail/disallow` (a signed-in device): takes an account off those allowed.
async fn mail_disallow(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailAccountBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    mail_unrule(&state, device, json_body(body)?, super::mail::disallow).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/mail/block` (a signed-in device): refuses an account's letters in any
/// mode (the hub learns it, S13).
async fn mail_block(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailAccountBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    mail_rule(&state, device, json_body(body)?, false).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/mail/unblock` (a signed-in device): lifts a block.
async fn mail_unblock(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailAccountBody>, JsonRejection>,
) -> Result<StatusCode, HubError> {
    let device = device_only(auth)?;
    mail_unrule(&state, device, json_body(body)?, super::mail::unblock).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The body of `POST /api/mailbox/withdraw`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WithdrawBody {
    library: String,
    id: String,
    /// The library's hub, when it is another one (V3 Phase 58.1).
    hub: Option<String>,
    /// With `hub`: the SHA-256 of the reply token given with the record (this hub does not
    /// hold the record, so it cannot tell).
    reply: Option<String>,
}

/// `POST /api/mailbox/withdraw` (a signed-in device only): withdraws a record the
/// device's account wrote into a library's mailbox, and the reply token given with it;
/// `{withdrawn}` tells whether there was such an open record.
async fn mailbox_withdraw(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<WithdrawBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let body = json_body(body)?;
    let Ok(library) = body.library.parse::<AccountId>() else {
        return Ok(Json(json!({ "withdrawn": false })));
    };
    let account = device.account;
    let id = body.id;
    if let Some(hub) = other_hub(&state, body.hub.as_deref())? {
        let reply = body.reply.as_deref().map(token_hash).transpose()?;
        let withdrawn = state
            .withdraw_elsewhere(account, &hub, library, id, reply)
            .await?;
        return Ok(Json(json!({ "withdrawn": withdrawn })));
    }
    let days = state.config().lending.access_request_days;
    let now = state.now();
    let withdrawn = state
        .db(move |conn| super::mailbox::withdraw(conn, account, &library, &id, days, now))
        .await?;
    if let Some(library) = withdrawn {
        state.0.held.signal(Topic::Requests(library));
    }
    tracing::debug!("mailbox record withdrawn");
    Ok(Json(json!({ "withdrawn": withdrawn.is_some() })))
}

/// The body of `POST /api/tokens/revoke`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    /// The SHA-256 of the reply token (base64url).
    hash: String,
}

/// `POST /api/tokens/revoke` (a signed-in device only): revokes a reply token of the
/// device's account; `{revoked}` tells whether it was one.
async fn revoke_reply_token(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<RevokeBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let device = device_only(auth)?;
    let hash = token_hash(&json_body(body)?.hash)?;
    let account = device.account;
    let revoked = state
        .db(move |conn| super::mailbox::revoke(conn, account, &hash))
        .await?;
    if let Some(ended) = &revoked {
        state.tell_revoked(account, ended);
    }
    Ok(Json(json!({ "revoked": revoked.is_some() })))
}

/// The query of `GET /api/library/mailbox`.
#[derive(Debug, Deserialize)]
struct MailboxQuery {
    since: Option<i64>,
    limit: Option<u32>,
}

/// `GET /api/library/mailbox?since=N&limit=M` (the library's token only): the
/// mailbox's records changed after `since`, in sequence order, as `/api/sync` pages
/// them: `{records: [{id, kind, seq, data, created_at, expires_at, sender: {account,
/// library, address}}], seq, more}`; a tombstone has neither `data` nor `sender`. The
/// sender of another hub has `hub` too: the ids are that hub's.
async fn mailbox_pull(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    query: Result<Query<MailboxQuery>, QueryRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let Query(query) = query.map_err(|_| HubError::BadRequest("invalid query"))?;
    let since = query.since.unwrap_or(0).max(0);
    let limit = query.limit.unwrap_or(SYNC_PAGE).clamp(1, SYNC_PAGE_MAX);
    let now = state.now();
    let (records, more, current) = state
        .read(move |conn| super::mailbox::pull(conn, library, since, limit, now))
        .await?;
    let seq = match records.last() {
        Some(last) if more => last.seq,
        _ => current.max(since),
    };
    let count = records.len();
    let records: Vec<_> = records
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "kind": r.kind,
                "seq": r.seq,
                "data": r.data.as_deref().map(encode),
                "created_at": r.created_at,
                "expires_at": r.expires_at,
                "sender": r.sender.map(|s| {
                    let mut sender = json!({
                        "account": s.account.to_string(),
                        "library": s.library.to_string(),
                        "address": s.address,
                    });
                    if let Some(hub) = s.hub {
                        sender["hub"] = json!(hub);
                    }
                    if let Some((generation, public)) = s.mail {
                        sender["mail"] = json!({
                            "generation": generation,
                            "public": URL_SAFE_NO_PAD.encode(public),
                        });
                    }
                    sender
                }),
            })
        })
        .collect();
    tracing::debug!(count, "mailbox pulled");
    Ok(Json(
        json!({ "records": records, "seq": seq, "more": more }),
    ))
}

/// The body of `POST /api/library/mailbox/delete`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MailboxDeleteBody {
    ids: Vec<String>,
}

/// `POST /api/library/mailbox/delete` (the library's token only): deletes records of
/// its mailbox it handled (at most [`MAX_SYNC_RECORDS`]); `{deleted}` counts them.
async fn mailbox_delete(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<MailboxDeleteBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let ids = json_body(body)?.ids;
    if ids.len() > MAX_SYNC_RECORDS {
        return Err(HubError::TooLarge);
    }
    let days = state.config().lending.access_request_days;
    let now = state.now();
    let deleted = state
        .db(move |conn| super::mailbox::delete(conn, library, &ids, days, now))
        .await?;
    // The mailbox's number moved: the library's next check reads it.
    state.0.held.forget(Topic::Requests(library));
    tracing::debug!(count = deleted, "mailbox records deleted");
    Ok(Json(json!({ "deleted": deleted })))
}

/// A token hash as answered: base64url of its 32 bytes.
fn hash_text(hash: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(hash)
}

/// `GET /api/library/read-tokens` (the library's token only): the hashes of its read
/// tokens, `{hashes}` (V3 Phase 50: the library deletes those it does not hold).
async fn read_tokens(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let hashes = state
        .read(move |conn| super::mailbox::read_tokens(conn, library))
        .await?;
    let hashes: Vec<String> = hashes.iter().map(hash_text).collect();
    Ok(Json(json!({ "hashes": hashes })))
}

/// The tokens of an answer: `[{hash, expires_at}]`.
fn given_json(tokens: &[super::mailbox::GivenToken]) -> serde_json::Value {
    tokens
        .iter()
        .map(|t| json!({ "hash": hash_text(&t.hash), "expires_at": t.expires_at }))
        .collect()
}

/// `GET /api/library/reply-tokens` (the library's token only): the reply tokens given
/// to it that are valid now, `{tokens: [{hash, expires_at}]}` (V3 Phase 50).
async fn reply_tokens(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let now = state.now();
    let tokens = state
        .read(move |conn| super::mailbox::given_tokens(conn, library, now))
        .await?;
    Ok(Json(json!({ "tokens": given_json(&tokens) })))
}

/// The body of `POST /api/library/reply-tokens/keep` and `/release`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokensBody {
    /// SHA-256 hashes (base64url), at most [`MAX_SYNC_RECORDS`].
    hashes: Vec<String>,
}

fn token_hashes(body: TokensBody) -> Result<Vec<[u8; 32]>, HubError> {
    if body.hashes.len() > MAX_SYNC_RECORDS {
        return Err(HubError::TooLarge);
    }
    body.hashes.iter().map(|h| token_hash(h)).collect()
}

/// `POST /api/library/reply-tokens/keep` (the library's token only): keeps reply tokens
/// given to it for `[lending] grant_reply_days` from now (a grant's tokens, renewed
/// while the library is online); `{tokens: [{hash, expires_at}]}` names those kept
/// (one missing is gone: withdrawn, revoked, expired, or its account deleted). A token of
/// another hub is renewed there (V3 Phase 58.1); while that hub does not answer, it is
/// named with the time it has.
async fn keep_reply_tokens(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<TokensBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let hashes = token_hashes(json_body(body)?)?;
    let days = state.config().lending.grant_reply_days;
    let now = state.now();
    let (mut kept, elsewhere) = state
        .db(move |conn| {
            Ok((
                super::mailbox::keep_tokens(conn, library, &hashes, days, now)?,
                super::mailbox::remote_tokens(conn, library, &hashes, now)?,
            ))
        })
        .await?;
    kept.extend(state.keep_elsewhere(library, elsewhere).await?);
    tracing::debug!(count = kept.len(), "reply tokens kept");
    Ok(Json(json!({ "tokens": given_json(&kept) })))
}

/// `POST /api/library/reply-tokens/release` (the library's token only): gives up
/// reply tokens given to it (a decline, a block, a removed access); `{released}`.
async fn release_reply_tokens(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    body: Result<Json<TokensBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let hashes = token_hashes(json_body(body)?)?;
    let released = state
        .db(move |conn| super::mailbox::release_tokens(conn, library, &hashes))
        .await?;
    state.tell_released(library, &released).await?;
    tracing::debug!(count = released.len(), "reply tokens released");
    Ok(Json(json!({ "released": released.len() })))
}

/// `PUT /api/library/read-tokens/{hash}` (the library's token only): registers a read
/// token by its SHA-256 (base64url), at most `[lending] max_grants`.
async fn add_read_token(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(hash): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let hash = token_hash(&hash)?;
    let max = state.config().lending.max_grants;
    let now = state.now();
    state
        .db(move |conn| super::mailbox::add_read_token(conn, library, &hash, max, now))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/library/read-tokens/{hash}` (the library's token only): deletes one
/// of its read tokens.
async fn delete_read_token(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(hash): Path<String>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let hash = token_hash(&hash)?;
    let deleted = state
        .db(move |conn| super::mailbox::delete_read_token(conn, library, &hash))
        .await?;
    state.0.held.forget(Topic::Requests(library));
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HubError::NotFound)
    }
}

/// `GET /api/library/blocks` (the library's token only): the accounts it blocks,
/// newest first, with their addresses now.
async fn blocks(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
) -> Result<Json<serde_json::Value>, HubError> {
    let library = library_only(auth)?;
    let list = state
        .read(move |conn| super::mailbox::blocks(conn, library))
        .await?;
    let blocks: Vec<_> = list
        .into_iter()
        .map(|b| {
            let mut block = json!({
                "account": b.account.to_string(),
                "address": b.address,
                "created_at": b.created_at,
            });
            if let Some(hub) = b.hub {
                block["hub"] = json!(hub);
            }
            block
        })
        .collect();
    Ok(Json(json!({ "blocks": blocks })))
}

/// The query of a call about an account: its hub, when it is another one (V3 Phase 58.1).
#[derive(Debug, Deserialize)]
struct BlockQuery {
    hub: Option<String>,
}

/// `PUT /api/library/blocks/{account}?hub=<name>` (the library's token only): blocks an account
/// of another library (its public id, as a mailbox record's sender names it), at most
/// `[lending] max_blocks`: its open records in the mailbox go, its next write is
/// refused (`blocked`).
async fn block(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(account): Path<String>,
    Query(query): Query<BlockQuery>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let account = public_id(&account)?;
    let hub = query.hub;
    let config = state.config();
    let (max, days) = (
        config.lending.max_blocks,
        config.lending.access_request_days,
    );
    let now = state.now();
    let new = state
        .db(move |conn| {
            super::mailbox::block(conn, library, &account, hub.as_deref(), max, days, now)
        })
        .await?;
    if new {
        state.0.held.signal(Topic::Requests(library));
        tracing::debug!("an account blocked");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/library/blocks/{account}?hub=<name>` (the library's token only): no longer
/// blocks the account.
async fn unblock(
    State(state): State<HubState>,
    Extension(auth): Extension<Auth>,
    Path(account): Path<String>,
    Query(query): Query<BlockQuery>,
) -> Result<StatusCode, HubError> {
    let library = library_only(auth)?;
    let account = public_id(&account)?;
    let hub = query.hub;
    let removed = state
        .db(move |conn| super::mailbox::unblock(conn, library, &account, hub.as_deref()))
        .await?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(HubError::NotFound)
    }
}

/// The reply token of `Authorization: Bearer`, valid now, after its daily limit
/// (`[lending] reply_writes_per_day`); sets `lender` to the library it was given to
/// once it is known (a refusal is counted for it).
async fn reply_auth(
    state: &HubState,
    headers: &HeaderMap,
    lender: &mut Option<i64>,
) -> Result<([u8; 32], super::mailbox::ReplyTo), HubError> {
    let token = bearer(headers).ok_or(HubError::Unauthorized)?;
    let hash: [u8; 32] = Sha256::digest(token.as_str().as_bytes()).into();
    let now = state.now();
    let (library, to) = state
        .db(move |conn| super::mailbox::reply_token(conn, &hash, now))
        .await?;
    *lender = Some(library);
    if let Err(wait) = state.0.reply_writes.begin(hash, Instant::now()) {
        tracing::debug!("refused a reply write: the token's day is used up");
        return Err(HubError::RateLimited(wait));
    }
    Ok((hash, to))
}

/// The answer of a reply route: `result`, a refusal counted for the `lender` library
/// when it is known.
fn reply_answer(
    result: Result<Json<serde_json::Value>, HubError>,
    lender: Option<i64>,
) -> Response {
    match (result, lender) {
        (Ok(json), _) => json.into_response(),
        (Err(e), Some(library)) => {
            operator::refused_for(e.into_response(), library, RefusedBy::Library)
        }
        (Err(e), None) => e.into_response(),
    }
}

/// The body of `POST /api/reply`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyBody {
    /// The writer's own id of the record.
    id: String,
    data: String,
}

/// `POST /api/reply` with `Authorization: Bearer <reply token>`: writes an `inbox`
/// record (sealed by the writer under the grant key, opaque to the hub) into the
/// token's account, at most `[lending] max_record_bytes`, `reply_records` live per
/// token, in the account's library's quota; the same `id` again overwrites it.
/// Answers `{seq}`. Refused while the operator pauses mail (`mail_paused`). A token of
/// another hub writes there through that hub (V3 Phase 58.1).
async fn reply_write(
    State(state): State<HubState>,
    headers: HeaderMap,
    body: Result<Json<ReplyBody>, JsonRejection>,
) -> Response {
    let mut lender = None;
    let result = write_reply(&state, &headers, body, &mut lender).await;
    reply_answer(result, lender)
}

/// [`reply_write`]'s work.
async fn write_reply(
    state: &HubState,
    headers: &HeaderMap,
    body: Result<Json<ReplyBody>, JsonRejection>,
    lender: &mut Option<i64>,
) -> Result<Json<serde_json::Value>, HubError> {
    let (hash, to) = reply_auth(state, headers, lender).await?;
    let body = json_body(body)?;
    if !valid_record_id(&body.id) {
        return Err(HubError::BadRequest("invalid record id"));
    }
    let config = state.config();
    let data = decode(
        &body.data,
        config.lending.max_record_bytes as usize,
        "invalid record data",
    )?;
    let now = state.now();
    let id = body.id;
    let library = lender.ok_or(HubError::Unauthorized)?;
    let seq = match to {
        ReplyTo::Here(token) => {
            let seq = state
                .db(move |conn| {
                    store::check_mail_pause(conn, now)?;
                    super::mailbox::reply_write(conn, &token, &id, Some(data), &config, now)
                })
                .await?;
            state.0.held.signal(Topic::Account(token.account));
            seq
        }
        ReplyTo::Elsewhere(hub) => {
            state
                .db(move |conn| store::check_mail_pause(conn, now))
                .await?;
            (state.reply_elsewhere(library, &hub, hash, id, Some(data))).await?
        }
    };
    state.count_outward(library, OutwardEvent::Reply);
    tracing::debug!("reply record written");
    Ok(Json(json!({ "seq": seq })))
}

/// The body of `POST /api/reply/delete`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyDeleteBody {
    id: String,
}

/// `POST /api/reply/delete` with `Authorization: Bearer <reply token>`: deletes an
/// `inbox` record the token wrote; `{deleted}` tells whether it was there.
async fn reply_delete(
    State(state): State<HubState>,
    headers: HeaderMap,
    body: Result<Json<ReplyDeleteBody>, JsonRejection>,
) -> Response {
    let mut lender = None;
    let result = delete_reply(&state, &headers, body, &mut lender).await;
    reply_answer(result, lender)
}

/// [`reply_delete`]'s work.
async fn delete_reply(
    state: &HubState,
    headers: &HeaderMap,
    body: Result<Json<ReplyDeleteBody>, JsonRejection>,
    lender: &mut Option<i64>,
) -> Result<Json<serde_json::Value>, HubError> {
    let (hash, to) = reply_auth(state, headers, lender).await?;
    let id = json_body(body)?.id;
    if !valid_record_id(&id) {
        return Err(HubError::BadRequest("invalid record id"));
    }
    let config = state.config();
    let now = state.now();
    let library = lender.ok_or(HubError::Unauthorized)?;
    let seq = match to {
        ReplyTo::Here(token) => {
            let seq = state
                .db(move |conn| super::mailbox::reply_write(conn, &token, &id, None, &config, now))
                .await?;
            if seq.is_some() {
                state.0.held.signal(Topic::Account(token.account));
            }
            seq
        }
        ReplyTo::Elsewhere(hub) => state.reply_elsewhere(library, &hub, hash, id, None).await?,
    };
    Ok(Json(json!({ "deleted": seq.is_some() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_tokens_are_parsed() {
        let mut headers = HeaderMap::new();
        assert!(bearer(&headers).is_none());
        headers.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer(&headers).unwrap().as_str(), "abc");
        headers.insert(header::AUTHORIZATION, "bearer  abc ".parse().unwrap());
        assert_eq!(bearer(&headers).unwrap().as_str(), "abc");
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(bearer(&headers).is_none());
        headers.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(bearer(&headers).is_none());
    }

    #[test]
    fn record_ids_are_restricted() {
        assert!(valid_record_id("0b4e7c2a-1f3d-4e5a-9b8c-7d6e5f4a3b2c"));
        assert!(valid_record_id(&"a".repeat(128)));
        assert!(!valid_record_id(""));
        assert!(!valid_record_id(&"a".repeat(129)));
        assert!(!valid_record_id("a/b"));
        assert!(!valid_record_id("a b"));
    }

    #[test]
    fn base64_fields_are_size_checked_before_decoding() {
        assert_eq!(decode(&encode(&[1, 2, 3]), 3, "x").unwrap(), [1, 2, 3]);
        assert!(matches!(
            decode(&encode(&[0; 4]), 3, "x"),
            Err(HubError::TooLarge)
        ));
        assert!(matches!(
            decode("!!", 3, "x"),
            Err(HubError::BadRequest("x"))
        ));
        assert!(matches!(
            decode(&"A".repeat(100), 3, "x"),
            Err(HubError::TooLarge)
        ));
    }
}
