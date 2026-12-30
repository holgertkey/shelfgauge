//! The hub server end to end through its router: libraries and hub invite codes,
//! member invites, sign-in, passwords, devices, the owner's pairing, blobs, library
//! isolation, quotas, expiry, takedown, sync and the limits of every route.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use shelfgauge::hub::config::{Auto, HubConfig, Registration};
use shelfgauge::hub::{Hub, HubError, HubState};
use shelfgauge::publication::format::PublicationId;
use tower::ServiceExt;

mod common;

const HOST: &str = "localhost:8743";

/// The start of the test clock (Unix seconds).
const T0: i64 = 1_800_000_000;

/// The header naming the account a library's token syncs.
const ACCOUNT: &str = "x-shelfgauge-account";

/// A hub in a temporary directory with a settable clock.
struct TestHub {
    dir: tempfile::TempDir,
    state: HubState,
    app: Router,
    clock: Arc<AtomicI64>,
}

/// An answer: status, headers, body.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!("{e}: {:?}", String::from_utf8_lossy(&self.body));
        })
    }

    fn error(&self) -> String {
        self.json()["error"].as_str().unwrap().to_owned()
    }
}

/// A library on the hub: its public id, token and owner account.
#[derive(Clone)]
struct Lib {
    id: String,
    token: String,
    owner: String,
    handle: String,
}

/// A device token of an account.
#[derive(Clone)]
struct Device {
    account: String,
    id: i64,
    token: String,
}

impl TestHub {
    /// A hub with open registration (no per-address library limit, a proof of work of
    /// 2 bits, no probation, no daily invite limit) and `edit` applied to the config.
    fn new(edit: impl FnOnce(&mut HubConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = HubConfig::default();
        config.libraries.registration = Registration::Open;
        config.libraries.new_libraries_per_address_per_day = 0;
        config.libraries.registration_pow = 2;
        config.libraries.probation_days = 0;
        config.libraries.invites_per_day = 0;
        edit(&mut config);
        let hub = Hub::with_config(dir.path(), config).unwrap();
        let clock = Arc::new(AtomicI64::new(T0));
        let state = {
            let clock = Arc::clone(&clock);
            HubState::with_clock(hub, move || clock.load(Ordering::Relaxed))
        };
        let app = shelfgauge::hub::router(state.clone())
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        Self {
            dir,
            state,
            app,
            clock,
        }
    }

    fn open() -> Self {
        Self::new(|_| {})
    }

    /// Moves the clock on; the marks of the calls so far are written first, as the
    /// serving hub does every minute.
    fn advance(&self, secs: i64) {
        self.state.hub().flush_seen().unwrap();
        self.clock.fetch_add(secs, Ordering::Relaxed);
    }

    fn now(&self) -> i64 {
        self.clock.load(Ordering::Relaxed)
    }

    async fn call(&self, method: Method, uri: &str, token: Option<&str>, body: Body) -> Answer {
        self.call_with(method, uri, token, body, |r| r).await
    }

    async fn call_with(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Body,
        edit: impl FnOnce(axum::http::request::Builder) -> axum::http::request::Builder,
    ) -> Answer {
        let mut request = edit(Request::builder().method(method).uri(uri));
        if !request
            .headers_ref()
            .is_some_and(|h| h.contains_key(header::HOST))
        {
            request = request.header(header::HOST, HOST);
        }
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = request.body(body).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            headers,
            body: body.to_vec(),
        }
    }

    async fn get(&self, uri: &str, token: Option<&str>) -> Answer {
        self.call(Method::GET, uri, token, Body::empty()).await
    }

    /// A JSON request with `method`.
    async fn send(&self, method: Method, uri: &str, token: Option<&str>, body: Value) -> Answer {
        self.call_with(method, uri, token, Body::from(body.to_string()), |r| {
            r.header(header::CONTENT_TYPE, "application/json")
        })
        .await
    }

    async fn post(&self, uri: &str, token: Option<&str>, body: Value) -> Answer {
        self.send(Method::POST, uri, token, body).await
    }

    async fn put(&self, uri: &str, token: &str, data: Vec<u8>) -> Answer {
        self.call(Method::PUT, uri, Some(token), Body::from(data))
            .await
    }

    async fn delete(&self, uri: &str, token: &str) -> Answer {
        self.call(Method::DELETE, uri, Some(token), Body::empty())
            .await
    }

    /// A sync request of a library's token for the account `account`.
    async fn sync_as(&self, lib: &Lib, account: &str, body: Option<Value>) -> Answer {
        let account = account.to_owned();
        match body {
            Some(body) => {
                self.call_with(
                    Method::POST,
                    "/api/sync",
                    Some(&lib.token),
                    Body::from(body.to_string()),
                    move |r| {
                        r.header(header::CONTENT_TYPE, "application/json")
                            .header(ACCOUNT, account)
                    },
                )
                .await
            }
            None => {
                self.call_with(
                    Method::GET,
                    "/api/sync",
                    Some(&lib.token),
                    Body::empty(),
                    move |r| r.header(ACCOUNT, account),
                )
                .await
            }
        }
    }

    /// Creates the library `handle` (with the hub invite code `invite` if given).
    async fn try_create_library(&self, invite: Option<&str>, handle: &str) -> Answer {
        let mut body = json!({ "handle": handle, "owner_name": "admin" });
        if let Some(invite) = invite {
            body["invite"] = json!(invite);
        }
        if let Some((challenge, nonces)) = self.solved_challenge().await {
            body["challenge"] = json!(challenge);
            body["nonces"] = json!(nonces);
        }
        self.post("/api/libraries", None, body).await
    }

    /// A challenge of `GET /api/libraries/challenge` with its answer, if the hub asks
    /// for one (and answers at all: a refusal is left to the creation).
    async fn solved_challenge(&self) -> Option<(String, Vec<u64>)> {
        if self.state.config().libraries.registration_pow == 0 {
            return None;
        }
        let answer = self.get("/api/libraries/challenge", None).await;
        if answer.status != StatusCode::OK {
            return None;
        }
        let json = answer.json();
        let challenge = json["challenge"].as_str()?.to_owned();
        let bits = json["bits"].as_u64().unwrap() as u8;
        let bytes = URL_SAFE_NO_PAD.decode(&challenge).unwrap();
        let nonces = shelfgauge_core::pow::solve(&bytes, bits).unwrap();
        Some((challenge, nonces.to_vec()))
    }

    async fn library(&self, handle: &str) -> Lib {
        let answer = self.try_create_library(None, handle).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
        let json = answer.json();
        Lib {
            id: json["library"].as_str().unwrap().to_owned(),
            token: json["token"].as_str().unwrap().to_owned(),
            owner: json["owner"].as_str().unwrap().to_owned(),
            handle: handle.to_owned(),
        }
    }

    /// A member invite of `lib` (for a new person, or a reset of `account`); its
    /// secret.
    async fn invite(&self, lib: &Lib, account: Option<&str>) -> String {
        let mut body = json!({ "payload": b64(b"sealed payload") });
        if let Some(account) = account {
            body["account"] = json!(account);
        }
        let answer = self
            .post("/api/library/invites", Some(&lib.token), body)
            .await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
        answer.json()["secret"].as_str().unwrap().to_owned()
    }

    async fn redeem(&self, secret: &str, name: Option<&str>, password: u8) -> Answer {
        let mut body = json!({ "secret": secret, "password": password_body(password) });
        if let Some(name) = name {
            body["name"] = json!(name);
        }
        self.post("/api/invites/redeem", None, body).await
    }

    /// A new member `name` of `lib` with the password `password`, signed in on one
    /// device.
    async fn member(&self, lib: &Lib, name: &str, password: u8) -> Device {
        let secret = self.invite(lib, None).await;
        let answer = self.redeem(&secret, Some(name), password).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
        issued(&answer)
    }

    async fn login(&self, address: &str, password: u8) -> Answer {
        self.post(
            "/api/login",
            None,
            json!({ "address": address, "login_key": b64(&[password; 32]) }),
        )
        .await
    }

    /// Pairs a phone with the owner account of `lib`.
    async fn pair_owner(&self, lib: &Lib) -> Device {
        let secret = self
            .post(
                "/api/pairings",
                Some(&lib.token),
                json!({ "payload": b64(b"slots") }),
            )
            .await;
        assert_eq!(secret.status, StatusCode::CREATED);
        let secret = secret.json()["secret"].as_str().unwrap().to_owned();
        let paired = self
            .post("/api/pair", None, json!({ "secret": secret }))
            .await;
        assert_eq!(paired.status, StatusCode::CREATED);
        assert_eq!(paired.json()["payload"], b64(b"slots"));
        issued(&paired)
    }

    /// Publishes a manifest of `len` bytes as publication `id` of `lib`.
    async fn publish(&self, lib: &Lib, id: &str, len: usize) -> Answer {
        self.put(&format!("/api/pub/{id}/manifest"), &lib.token, blob(len, 0))
            .await
    }

    fn blob_files(&self) -> usize {
        walk(&self.dir.path().join("blobs"))
    }
}

fn walk(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .map(|e| {
            let path = e.unwrap().path();
            if path.is_dir() { walk(&path) } else { 1 }
        })
        .sum()
}

fn issued(answer: &Answer) -> Device {
    let json = answer.json();
    Device {
        account: json["account"].as_str().unwrap().to_owned(),
        id: json["device"].as_i64().unwrap(),
        token: json["token"].as_str().unwrap().to_owned(),
    }
}

/// A password as the browser sends it: login key, salt and bundle all of `byte`.
fn password_body(byte: u8) -> Value {
    json!({
        "login_key": b64(&[byte; 32]),
        "salt": b64(&[byte; 16]),
        "kdf": { "memory_kib": 19456, "iterations": 2 },
        "bundle": b64(&[byte; 40]),
    })
}

/// A well-formed sealed blob (format version 2, no header) of `len` bytes after the
/// framing.
fn blob(len: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![0, 2, 0, 0];
    data.extend_from_slice(&[7; 12]);
    data.extend(std::iter::repeat_n(fill, len.max(16)));
    data
}

fn pub_id(byte: u8) -> String {
    PublicationId::new([byte; 16]).to_string()
}

fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

#[tokio::test]
async fn info_is_public_and_tells_the_limits() {
    let hub = TestHub::new(|c| c.limits.publication_expiry_days = 30);
    let info = hub.get("/api/info", None).await;
    assert_eq!(info.status, StatusCode::OK);
    let json = info.json();
    assert_eq!(json["service"], "shelfgauge-hub");
    assert_eq!(json["formats"], json!({ "min": 2, "max": 2 }));
    assert_eq!(json["registration"], "open");
    assert_eq!(json["limits"]["max_blob_bytes"], 64 * 1024 * 1024);
    assert_eq!(json["limits"]["publication_expiry_days"], 30);
    assert_eq!(json["limits"]["max_library_accounts"], 16);
    assert_eq!(json["limits"]["member_invite_max_days"], 7);
    assert_eq!(json["quotas"]["max_devices"], 5);
    assert_eq!(
        json["lending"],
        json!({
            "access_request_days": 30,
            "max_record_bytes": 4096,
            "outsiders": false,
            "book_requests_per_day": 3,
            "book_request_days": 7,
            "max_lent_copy_days": 3,
            "max_grants": 500,
        })
    );
    assert_eq!(json["operator"]["terms_version"], "");
    assert_eq!(
        json["passwords"],
        json!({ "algorithm": "argon2id", "memory_kib": 19456, "iterations": 2, "parallelism": 1 })
    );
    assert_eq!(info.headers[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn creating_a_library_needs_a_one_time_invite_by_default() {
    let hub = TestHub::new(|c| c.libraries = Default::default());
    let refused = hub.try_create_library(None, "smiths").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.error(), "invite_required");
    let (code, expires) = hub.state.hub().invite(hub.now()).unwrap();
    assert_eq!(expires, hub.now() + 7 * 86_400);
    let wrong = hub.try_create_library(Some("not-the-code"), "smiths").await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    let created = hub.try_create_library(Some(code.as_str()), "smiths").await;
    assert_eq!(created.status, StatusCode::CREATED);
    let again = hub.try_create_library(Some(code.as_str()), "joneses").await;
    assert_eq!(again.error(), "invite_required", "used up");
    let late = hub.state.hub().invite(hub.now()).unwrap().0;
    hub.advance(7 * 86_400);
    let expired = hub.try_create_library(Some(late.as_str()), "joneses").await;
    assert_eq!(expired.error(), "invite_required");
}

#[tokio::test]
async fn handles_are_unique_and_follow_the_format() {
    let hub = TestHub::new(|c| c.libraries.max_libraries = 2);
    let lib = hub.library("Smiths").await;
    assert_eq!(lib.handle, "Smiths");
    let taken = hub.try_create_library(None, " smiths ").await;
    assert_eq!(taken.status, StatusCode::CONFLICT);
    assert_eq!(taken.error(), "handle_taken");
    for bad in ["ab", "a b c", "-abc", "смиты", &"x".repeat(33)] {
        let answer = hub.try_create_library(None, bad).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let bad_owner = hub
        .post(
            "/api/libraries",
            None,
            json!({ "handle": "joneses", "owner_name": "a" }),
        )
        .await;
    assert_eq!(bad_owner.status, StatusCode::BAD_REQUEST);
    hub.library("joneses").await;
    let full = hub.try_create_library(None, "third").await;
    assert_eq!(full.status, StatusCode::FORBIDDEN);
    assert_eq!(full.error(), "quota_exceeded");
}

#[tokio::test]
async fn the_api_needs_a_valid_token() {
    let hub = TestHub::open();
    for uri in ["/api/account", "/api/devices", "/api/pub", "/api/sync"] {
        let answer = hub.get(uri, None).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(answer.headers[header::WWW_AUTHENTICATE], "Bearer");
        assert_eq!(answer.error(), "unauthorized");
        let wrong = hub.get(uri, Some("made-up")).await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let library = hub.get("/api/account", Some(&lib.token)).await.json();
    assert_eq!(library["library"], lib.id.as_str());
    assert_eq!(library["handle"], "smiths");
    assert_eq!(library["owner"], lib.owner.as_str());
    assert_eq!(library["usage"]["accounts"], 2);
    assert!(library.get("account").is_none());
    let member = hub.get("/api/account", Some(&olga.token)).await.json();
    assert_eq!(member["library"], lib.id.as_str());
    assert_eq!(member["account"], olga.account.as_str());
    assert_eq!(member["name"], "olga");
    assert_eq!(member["role"], "reader");
    assert_eq!(member["device"], olga.id);
    assert_eq!(member["has_password"], true);
}

#[tokio::test]
async fn library_tokens_and_member_devices_keep_to_their_routes() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let id = pub_id(1);
    assert_eq!(hub.publish(&lib, &id, 10).await.status, StatusCode::CREATED);
    // A member reads, never publishes or deletes.
    let upload = hub
        .put(
            &format!("/api/pub/{}/manifest", pub_id(2)),
            &olga.token,
            blob(10, 0),
        )
        .await;
    assert_eq!(upload.status, StatusCode::FORBIDDEN);
    assert_eq!(upload.error(), "forbidden");
    let replace = hub
        .put(&format!("/api/pub/{id}/manifest"), &olga.token, blob(10, 1))
        .await;
    assert_eq!(replace.status, StatusCode::FORBIDDEN);
    assert_eq!(
        hub.delete(&format!("/api/pub/{id}"), &olga.token)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    for (method, uri) in [
        (Method::GET, "/api/library/accounts"),
        (Method::POST, "/api/library/invites"),
        (Method::DELETE, "/api/library"),
        (Method::GET, "/api/library/owner/devices"),
    ] {
        let answer = hub
            .send(
                method.clone(),
                uri,
                Some(&olga.token),
                json!({ "payload": "" }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    // The library's token is not a device.
    for (method, uri) in [
        (Method::GET, "/api/devices"),
        (Method::GET, "/api/bundle"),
        (Method::DELETE, "/api/account"),
    ] {
        let answer = hub
            .send(
                method.clone(),
                uri,
                Some(&lib.token),
                json!({ "login_key": b64(&[0; 32]) }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    let got = hub
        .get(&format!("/api/pub/{id}/manifest"), Some(&olga.token))
        .await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, blob(10, 0));
}

/// V3 Phase 56.12: libraries send no `days`, so the operator's setting is what counts,
/// also above a week.
#[tokio::test]
async fn an_invite_without_days_is_valid_as_long_as_the_hub_allows() {
    let hub = TestHub::new(|c| c.libraries.member_invite_max_days = 30);
    let lib = hub.library("smiths").await;
    let days = |body: Value| {
        let (hub, token) = (&hub, lib.token.clone());
        async move {
            let created = hub.post("/api/library/invites", Some(&token), body).await;
            let expires = created.json()["expires_at"].as_i64().unwrap();
            (expires - hub.now()) / 86_400
        }
    };
    let payload = b64(b"sealed");
    assert_eq!(days(json!({ "payload": payload })).await, 30);
    assert_eq!(days(json!({ "payload": payload, "days": 3 })).await, 3);
    assert_eq!(days(json!({ "payload": payload, "days": 90 })).await, 30);
}

#[tokio::test]
async fn an_invite_creates_one_account_and_is_spent_only_by_it() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let created = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"sealed"), "days": 30 }),
        )
        .await
        .json();
    // The lifetime is capped by `member_invite_max_days`.
    assert_eq!(created["expires_at"], hub.now() + 7 * 86_400);
    let secret = created["secret"].as_str().unwrap();
    let invite_id = created["id"].as_str().unwrap();
    let preview = hub
        .post("/api/invites/preview", None, json!({ "secret": secret }))
        .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(
        preview.json(),
        json!({
            "kind": "new",
            "handle": "smiths",
            "name": null,
            "payload": b64(b"sealed"),
            "expires_at": hub.now() + 7 * 86_400,
        })
    );
    // Opening it twice spends nothing; a taken name neither.
    hub.post("/api/invites/preview", None, json!({ "secret": secret }))
        .await;
    let taken = hub.redeem(secret, Some("Admin"), 1).await;
    assert_eq!(taken.status, StatusCode::CONFLICT);
    assert_eq!(taken.error(), "name_taken");
    let bad = hub.redeem(secret, Some("o"), 1).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let weak = hub
        .post(
            "/api/invites/redeem",
            None,
            json!({
                "secret": secret,
                "name": "olga",
                "password": {
                    "login_key": b64(&[1; 32]),
                    "salt": b64(&[1; 16]),
                    "kdf": { "memory_kib": 19455, "iterations": 2 },
                    "bundle": b64(&[1; 40]),
                },
            }),
        )
        .await;
    assert_eq!(weak.status, StatusCode::BAD_REQUEST, "below the minimum");
    let redeemed = hub.redeem(secret, Some(" Olga "), 1).await;
    assert_eq!(redeemed.status, StatusCode::CREATED);
    let olga = issued(&redeemed);
    assert_eq!(redeemed.json()["library"], lib.id.as_str());
    let again = hub.redeem(secret, Some("olga2"), 1).await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
    assert_eq!(again.error(), "invalid_secret");
    let preview = hub
        .post("/api/invites/preview", None, json!({ "secret": secret }))
        .await;
    assert_eq!(preview.error(), "invalid_secret");

    let list = hub
        .get("/api/library/accounts", Some(&lib.token))
        .await
        .json();
    let accounts = list["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["id"], lib.owner.as_str());
    assert_eq!(accounts[0]["role"], "owner");
    assert_eq!(accounts[0]["has_password"], false);
    assert_eq!(accounts[1]["id"], olga.account.as_str());
    assert_eq!(accounts[1]["name"], "olga");
    assert_eq!(accounts[1]["invite"], invite_id);
    assert_eq!(accounts[1]["devices"], 1);
    assert_eq!(accounts[1]["last_seen_at"], hub.now());

    // An expired invite and a withdrawn one spend nothing.
    let late = hub.invite(&lib, None).await;
    hub.advance(7 * 86_400);
    assert_eq!(
        hub.redeem(&late, Some("ivan"), 2).await.error(),
        "invalid_secret"
    );
    let withdrawn = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await
        .json();
    let path = format!("/api/library/invites/{}", withdrawn["id"].as_str().unwrap());
    assert_eq!(
        hub.delete(&path, &lib.token).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.delete(&path, &lib.token).await.status,
        StatusCode::NOT_FOUND
    );
    let secret = withdrawn["secret"].as_str().unwrap();
    assert_eq!(
        hub.redeem(secret, Some("ivan"), 2).await.error(),
        "invalid_secret"
    );
}

#[tokio::test]
async fn a_library_holds_at_most_sixteen_accounts_with_pending_invites() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    hub.member(&lib, "olga", 1).await;
    for _ in 0..14 {
        hub.invite(&lib, None).await;
    }
    let full = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await;
    assert_eq!(full.status, StatusCode::FORBIDDEN);
    assert_eq!(full.error(), "quota_exceeded");
    // A reset is no new account.
    let olga = hub
        .get("/api/library/accounts", Some(&lib.token))
        .await
        .json()["accounts"][1]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.invite(&lib, Some(&olga)).await;
    let owner = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p"), "account": lib.owner }),
        )
        .await;
    assert_eq!(
        owner.status,
        StatusCode::FORBIDDEN,
        "the owner is not reset"
    );
    let other = hub.library("joneses").await;
    let foreign = hub
        .post(
            "/api/library/invites",
            Some(&other.token),
            json!({ "payload": b64(b"p"), "account": olga }),
        )
        .await;
    assert_eq!(
        foreign.status,
        StatusCode::NOT_FOUND,
        "another library's account"
    );
}

#[tokio::test]
async fn max_members_is_a_setting_below_the_profile_limit() {
    let hub = TestHub::new(|c| c.libraries.max_members = 3);
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["limits"]["max_library_accounts"], 3);
    let lib = hub.library("smiths").await;
    hub.member(&lib, "olga", 1).await;
    hub.invite(&lib, None).await;
    let full = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await;
    assert_eq!(full.error(), "quota_exceeded", "owner, olga and one invite");
}

/// A reload puts a new `hub.toml` in force for the next request, keeps the limiters'
/// counts and the restart-only keys, and an invalid file changes nothing.
#[tokio::test]
async fn a_reload_changes_a_limit_seen_by_the_next_request() {
    let hub = TestHub::new(|c| c.limits.requests_per_minute = 2);
    let lib = hub.library("smiths").await;
    let config_path = hub.dir.path().join("hub.toml");
    for _ in 0..2 {
        assert_eq!(
            hub.get("/api/pub", Some(&lib.token)).await.status,
            StatusCode::OK
        );
    }
    assert_eq!(
        hub.get("/api/pub", Some(&lib.token)).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );

    // An unknown key: refused, the old values stay.
    std::fs::write(&config_path, "[limits]\nrequests_per_mintue = 600\n").unwrap();
    assert!(hub.state.reload().is_err());
    assert_eq!(hub.state.config().limits.requests_per_minute, 2);

    std::fs::write(
        &config_path,
        "[libraries]\nregistration = \"open\"\nnew_libraries_per_address_per_day = 0\n\
         max_members = 2\n\
         [server]\nport = 9999\n\
         [operator]\nterms_version = \"2026-11-24\"\n\
         [limits]\nrequests_per_minute = 6000\nmax_blob_bytes = 2048\n",
    )
    .unwrap();
    let reloaded = hub.state.reload().unwrap();
    assert_eq!(
        reloaded.restart_needed,
        ["server.port", "limits.max_blob_bytes"]
    );
    assert!(
        reloaded
            .changed
            .contains(&"limits.requests_per_minute".to_owned()),
        "{:?}",
        reloaded.changed
    );
    let config = hub.state.config();
    assert_eq!(
        config.server.port,
        shelfgauge::hub::config::DEFAULT_HUB_PORT
    );
    assert_eq!(config.limits.max_blob_bytes, 64 * 1024 * 1024);
    // The empty bucket refills at the new rate (100 a second).
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        hub.get("/api/pub", Some(&lib.token)).await.status,
        StatusCode::OK
    );
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["operator"]["terms_version"], "2026-11-24");
    assert_eq!(info["limits"]["max_library_accounts"], 2);
    assert_eq!(info["limits"]["max_blob_bytes"], 64 * 1024 * 1024);
}

#[test]
fn a_hub_toml_with_an_unknown_key_or_a_contradiction_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(&path, "[limits]\nmax_held_call = 1\n").unwrap();
    let error = Hub::open(dir.path(), false).unwrap_err().to_string();
    assert!(error.contains("limits.max_held_call"), "{error}");
    assert!(shelfgauge::hub::check_config(dir.path()).is_err());
    std::fs::write(
        &path,
        "[limits]\nmax_held_calls = 1\nmax_held_calls_per_token = 2\n",
    )
    .unwrap();
    let error = Hub::open(dir.path(), false).unwrap_err().to_string();
    assert!(error.contains("max_held_calls_per_token"), "{error}");
    // `max_total_bytes` set to 0: "auto" would find the disk (Phase A).
    std::fs::write(
        &path,
        "[libraries]\nregistration = \"open\"\n[limits]\nmax_total_bytes = 0\n",
    )
    .unwrap();
    let (_, warnings) = shelfgauge::hub::check_config(dir.path()).unwrap();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let empty = tempfile::tempdir().unwrap();
    assert!(
        shelfgauge::hub::check_config(empty.path()).is_err(),
        "no hub.toml"
    );
}

#[tokio::test]
async fn refusals_are_counted_and_reach_the_status_row() {
    let hub = TestHub::new(|c| c.limits.requests_per_minute = 1);
    let lib = hub.library("smiths").await;
    hub.get("/api/pub", Some(&lib.token)).await;
    let refused = hub.get("/api/pub", Some(&lib.token)).await;
    assert_eq!(refused.error(), "rate_limited");
    hub.state.write_status().unwrap();
    let row = hub.state.hub().status_row().unwrap().unwrap();
    assert_eq!(row.started_at, T0);
    assert_eq!(row.version, shelfgauge::VERSION);
    assert_eq!(row.counters.refused_today["rate_limited"], 1);
    assert_eq!(row.counters.refused_last_hour, 1);
    assert_eq!(row.counters.held, 0);
}

/// Phase A: the serving hub writes the open-files limit it raised at its start to its
/// status row, and `hub status` warns when it is too small for `max_held_calls`.
#[tokio::test]
async fn the_status_report_warns_about_a_small_open_files_limit() {
    use shelfgauge::hub::machine::OpenFiles;
    let hub = TestHub::new(|c| {
        c.libraries.max_libraries = 10;
        c.limits.max_total_bytes = Auto::Value(1 << 30);
        c.limits.max_held_calls = Auto::Value(4096);
    });
    let dir = hub.dir.path();
    let _lock = shelfgauge::hub::PidLock::acquire(dir).unwrap();
    hub.state.write_status().unwrap();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(
        report.warnings.is_empty(),
        "unknown: no warning {:?}",
        report.warnings
    );

    hub.state.hub().set_open_files(OpenFiles {
        soft: 1024,
        hard: 1024,
    });
    hub.state.write_status().unwrap();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("open-files limit is 1024")),
        "{:?}",
        report.warnings
    );
    std::fs::write(dir.join("hub.toml"), "[limits]\nmax_held_calls = 4096\n").unwrap();
    let reloaded = hub.state.hub().reload().unwrap();
    assert!(
        reloaded.warnings.iter().any(|w| w.contains("8448")),
        "{:?}",
        reloaded.warnings
    );
}

#[tokio::test]
async fn the_status_report_warns_about_what_needs_the_operator() {
    let hub = TestHub::new(|c| {
        c.libraries.max_libraries = 10;
        c.limits.max_total_bytes = Auto::Value(1 << 30);
    });
    let dir = hub.dir.path();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(!report.serving);
    assert!(
        report.warnings.iter().any(|w| w.contains("no hub serves")),
        "{:?}",
        report.warnings
    );

    let _lock = shelfgauge::hub::PidLock::acquire(dir).unwrap();
    let lib = hub.library("smiths").await;
    hub.state.write_status().unwrap();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(report.serving, "{:?}", report.warnings);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(report.counts.libraries, 1);
    assert_eq!(report.counts.accounts, 1);
    assert_eq!(report.counts.new_libraries_day, 1);

    // An edited hub.toml, then a stale row.
    std::fs::write(dir.join("hub.toml"), "").unwrap();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(
        report.warnings.iter().any(|w| w.contains("hub reload")),
        "{:?}",
        report.warnings
    );
    hub.advance(600);
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(!report.serving, "the row is stale");
    assert!(lib.token.len() > 10);
}

#[tokio::test]
async fn the_serving_hub_writes_its_warnings_for_a_watch_script() {
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("watch.txt");
    let path = file.to_str().unwrap().to_owned();
    let hub = TestHub::new(move |c| {
        c.libraries.max_libraries = 1;
        c.limits.max_total_bytes = Auto::Value(1 << 30);
        c.watch.status_file = path;
    });
    hub.state.write_status().unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text, format!("shelfgauge-hub-watch 1\nwritten_at {T0}\n"));
    hub.library("smiths").await;
    hub.state.write_status().unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let warnings: Vec<&str> = text.lines().filter(|l| l.starts_with("warning ")).collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("no room for new ones"), "{text}");
    assert!(!text.contains("smiths"), "no library is named");
}

#[tokio::test]
async fn operator_actions_are_logged_and_told_to_the_library() {
    let hub = TestHub::open();
    hub.library("smiths").await;
    let hub_ref = hub.state.hub();
    let id = hub_ref.libraries().unwrap()[0].id;
    let own = shelfgauge::hub::LibraryQuotas {
        max_bytes: Some(1 << 20),
        max_publications: None,
    };
    assert!(
        hub_ref
            .set_library_quotas_by_operator(id, &own, "the disk is small", hub.now())
            .unwrap()
    );
    let missing: PublicationId = pub_id(9).parse().unwrap();
    assert_eq!(
        hub_ref
            .takedown_by_operator(&missing, "a complaint", hub.now())
            .unwrap(),
        None
    );
    let notices = hub_ref.notices(id).unwrap();
    assert_eq!(notices.len(), 1, "no notice for an unknown publication");
    assert_eq!(notices[0].kind, "quota");
    assert_eq!(notices[0].reason, "the disk is small");
    assert_eq!(
        notices[0].detail,
        "max_bytes=1048576 max_publications=default"
    );
    assert!(
        hub_ref
            .delete_library_by_operator(id, "asked to", true, hub.now())
            .unwrap()
    );
    let log = hub_ref.log_entries(None, 10).unwrap();
    let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["delete-library", "takedown", "quota"]);
    assert_eq!(hub_ref.log_entries(Some(id), 10).unwrap().len(), 2);
    assert!(
        hub_ref.notices(id).unwrap().is_empty(),
        "gone with the library"
    );
}

fn records(data: u8) -> Value {
    json!({ "records": [{ "kind": "p", "id": "p1", "data": b64(&[data; 40]) }] })
}

/// A suspended library and its accounts may read, sign in and export, and nothing
/// else; the admin learns of it with the reason; a resume lifts it.
#[tokio::test]
async fn a_suspended_library_only_reads() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    push_one(&hub, &olga.token, "p", "p0").await;
    assert_eq!(
        hub.publish(&lib, &pub_id(1), 100).await.status,
        StatusCode::CREATED
    );
    let pending = hub.invite(&lib, None).await;
    let id = hub.state.hub().libraries().unwrap()[0].id;
    let reason = "reported for spam";
    assert_eq!(
        hub.state
            .hub()
            .set_library_suspended(id, true, reason, hub.now())
            .unwrap(),
        Some(true)
    );

    let refused = |answer: Answer, what: &str| {
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{what}");
        assert_eq!(answer.error(), "suspended", "{what}");
    };
    refused(
        hub.post("/api/sync", Some(&olga.token), records(2)).await,
        "a member's push",
    );
    refused(
        hub.sync_as(&lib, &olga.account, Some(records(3))).await,
        "the library's push",
    );
    refused(hub.publish(&lib, &pub_id(2), 100).await, "publishing");
    refused(
        hub.delete(&format!("/api/pub/{}", pub_id(1)), &lib.token)
            .await,
        "deleting a book",
    );
    refused(
        hub.post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await,
        "an invite",
    );
    refused(
        hub.redeem(&pending, Some("ivan"), 2).await,
        "a pending invite of someone new",
    );
    refused(
        hub.post(
            "/api/library/handle",
            Some(&lib.token),
            json!({ "handle": "other" }),
        )
        .await,
        "a new handle",
    );
    refused(
        hub.delete("/api/library", &lib.token).await,
        "deleting the library",
    );
    // Everything outward stops, a person's and the library's (concept 3.6).
    for (path, token) in [
        ("/api/mailbox", &olga.token),
        ("/api/mail", &olga.token),
        ("/api/mail/group", &olga.token),
        ("/api/library/mail", &lib.token),
        ("/api/library/mail/auto", &lib.token),
    ] {
        refused(hub.post(path, Some(token), json!({})).await, path);
    }

    // Reading, signing in and looking after devices still work.
    let pulled = hub.get("/api/sync", Some(&olga.token)).await;
    assert_eq!(pulled.status, StatusCode::OK);
    assert_eq!(
        pulled.json()["records"].as_array().unwrap().len(),
        1,
        "export works"
    );
    assert_eq!(
        hub.get(
            &format!("/api/pub/{}/manifest", pub_id(1)),
            Some(&olga.token)
        )
        .await
        .status,
        StatusCode::OK
    );
    let signed_in = hub.login("olga.smiths", 1).await;
    assert_eq!(signed_in.status, StatusCode::CREATED);
    let second = issued(&signed_in);
    let account = hub.get("/api/account", Some(&second.token)).await.json();
    assert_eq!(account["suspended"], "library");
    assert_eq!(
        hub.delete(&format!("/api/devices/{}", second.id), &second.token)
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    let state = hub.get("/api/library/state", Some(&lib.token)).await;
    assert_eq!(state.status, StatusCode::OK);
    let state = state.json();
    assert_eq!(state["suspended"], true);
    assert_eq!(state["notices"][0]["kind"], "suspended");
    assert_eq!(state["notices"][0]["reason"], reason);
    assert_eq!(
        hub.get("/api/library/state", Some(&olga.token))
            .await
            .status,
        StatusCode::FORBIDDEN,
        "the library's token only"
    );

    assert_eq!(
        hub.state
            .hub()
            .set_library_suspended(id, false, "cleared", hub.now())
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        hub.post("/api/sync", Some(&olga.token), records(4))
            .await
            .status,
        StatusCode::OK
    );
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["suspended"], false);
    assert_eq!(state["notices"][1]["kind"], "resumed");
    let log: Vec<String> = (hub.state.hub().log_entries(Some(id), 10).unwrap().iter())
        .map(|e| e.action.clone())
        .collect();
    assert_eq!(log, ["resume", "suspend"]);
}

#[tokio::test]
async fn a_suspended_account_only_reads_and_its_library_goes_on() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let ivan = hub.member(&lib, "ivan", 2).await;
    let h = hub.state.hub();
    let account = h.account("olga", "smiths").unwrap().unwrap();
    assert!(
        h.set_account_suspended(&account, true, "a complaint", hub.now())
            .unwrap()
    );
    assert!(
        !h.set_account_suspended(&account, true, "again", hub.now())
            .unwrap()
    );

    let push = hub.post("/api/sync", Some(&olga.token), records(1)).await;
    assert_eq!(push.error(), "suspended");
    for path in ["/api/mailbox", "/api/mail", "/api/mail/group"] {
        let answer = hub.post(path, Some(&olga.token), json!({})).await;
        assert_eq!(answer.error(), "suspended", "{path}");
    }
    assert_eq!(
        hub.sync_as(&lib, &olga.account, Some(records(1)))
            .await
            .error(),
        "suspended"
    );
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        hub.get("/api/account", Some(&olga.token)).await.json()["suspended"],
        "account"
    );
    // The others and the library itself go on.
    assert_eq!(
        hub.post("/api/sync", Some(&ivan.token), records(1))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        hub.publish(&lib, &pub_id(1), 10).await.status,
        StatusCode::CREATED
    );
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["suspended"], false);
    assert_eq!(state["notices"][0]["kind"], "account_suspended");
    assert_eq!(state["notices"][0]["account"], olga.account);

    // The library's own account goes with its library; deleting needs a suspension.
    let owner = h.account("admin", "smiths").unwrap().unwrap();
    assert!(
        h.set_account_suspended(&owner, true, "x", hub.now())
            .is_err()
    );
    let ivan_account = h.account("ivan", "smiths").unwrap().unwrap();
    assert!(
        h.delete_account_by_operator(&ivan_account, "x", false, hub.now())
            .is_err()
    );
    let account = h.account("olga", "smiths").unwrap().unwrap();
    h.delete_account_by_operator(&account, "the complaint stands", false, hub.now())
        .unwrap();
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    h.delete_account_by_operator(&ivan_account, "abuse", true, hub.now())
        .unwrap();
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    let kinds: Vec<&str> = (state["notices"].as_array().unwrap().iter())
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["account_suspended", "account_deleted", "account_deleted"]
    );
}

#[tokio::test]
async fn only_a_suspended_library_is_deleted_unless_at_once() {
    let hub = TestHub::open();
    hub.library("smiths").await;
    hub.library("joneses").await;
    let h = hub.state.hub();
    let ids: Vec<i64> = h.libraries().unwrap().iter().map(|l| l.id).collect();
    assert!(matches!(
        h.delete_library_by_operator(ids[0], "x", false, hub.now()),
        Err(HubError::Forbidden(_))
    ));
    h.set_library_suspended(ids[0], true, "x", hub.now())
        .unwrap();
    assert!(
        h.delete_library_by_operator(ids[0], "x", false, hub.now())
            .unwrap()
    );
    assert!(
        h.delete_library_by_operator(ids[1], "abuse", true, hub.now())
            .unwrap()
    );
    assert!(
        !h.delete_library_by_operator(ids[1], "x", true, hub.now())
            .unwrap()
    );
}

#[tokio::test]
async fn the_hubs_notice_is_in_info() {
    let hub = TestHub::open();
    assert_eq!(
        hub.get("/api/info", None).await.json()["notice"],
        Value::Null
    );
    hub.state
        .hub()
        .set_hub_notice(Some("Maintenance at 22:00 UTC"), hub.now())
        .unwrap();
    // Read again at a reload (and else within a minute).
    std::fs::write(
        hub.dir.path().join("hub.toml"),
        "[libraries]\nregistration = \"open\"\nnew_libraries_per_address_per_day = 0\n",
    )
    .unwrap();
    hub.state.reload().unwrap();
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["notice"]["text"], "Maintenance at 22:00 UTC");
    assert_eq!(info["notice"]["at"], T0);
    hub.state.hub().set_hub_notice(None, hub.now()).unwrap();
    assert_eq!(hub.state.hub().hub_notice().unwrap(), None);
    let log = hub.state.hub().log_entries(None, 5).unwrap();
    assert_eq!(log[0].action, "notice-clear");
    assert_eq!(log[1].detail, "Maintenance at 22:00 UTC");
}

#[test]
fn one_hub_serves_a_data_directory() {
    use shelfgauge::hub::PidLock;
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(PidLock::serving(dir.path()).unwrap(), None);
    let lock = PidLock::acquire(dir.path()).unwrap();
    assert_eq!(
        PidLock::serving(dir.path()).unwrap(),
        Some(std::process::id())
    );
    assert!(matches!(
        PidLock::acquire(dir.path()),
        Err(HubError::AlreadyServing)
    ));
    drop(lock);
    // The files stay, but nobody holds the lock: no hub.
    assert!(dir.path().join("hub.pid").is_file());
    assert!(dir.path().join("hub.lock").is_file());
    assert_eq!(PidLock::serving(dir.path()).unwrap(), None);
    PidLock::acquire(dir.path()).unwrap();
}

#[tokio::test]
async fn unknown_addresses_get_the_same_fake_salt_every_time() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    hub.member(&lib, "olga", 1).await;
    let hub = &hub;
    let prelogin = |address: &'static str| async move {
        hub.post("/api/prelogin", None, json!({ "address": address }))
            .await
    };
    let real = prelogin("olga.smiths").await.json();
    assert_eq!(real["salt"], b64(&[1; 16]));
    assert_eq!(real["kdf"]["memory_kib"], 19456);
    let unknown_name = prelogin("nobody.smiths").await.json();
    let unknown_handle = prelogin("olga.nowhere").await.json();
    let no_password = prelogin("admin.smiths").await.json();
    for fake in [&unknown_name, &unknown_handle, &no_password] {
        let salt = URL_SAFE_NO_PAD
            .decode(fake["salt"].as_str().unwrap())
            .unwrap();
        assert_eq!(salt.len(), 16, "the shape of a real salt");
        assert_eq!(fake["kdf"], real["kdf"]);
        assert_ne!(fake["salt"], real["salt"]);
    }
    assert_ne!(unknown_name["salt"], unknown_handle["salt"]);
    assert_eq!(prelogin("nobody.smiths").await.json(), unknown_name);
    assert_eq!(prelogin(" NoBody.Smiths ").await.json(), unknown_name);
    for bad in ["nobody", "nobody@smiths", "nobody.smiths@hub.example.org"] {
        assert_eq!(
            prelogin(bad).await.status,
            StatusCode::BAD_REQUEST,
            "the sign-in form is name.library only: {bad}"
        );
    }
}

#[tokio::test]
async fn signing_in_adds_a_device_and_tells_nothing_about_addresses() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let phone = hub.login("Olga.Smiths", 1).await;
    assert_eq!(phone.status, StatusCode::CREATED);
    let phone = issued(&phone);
    assert_eq!(phone.account, olga.account);
    assert_ne!(phone.token, olga.token);
    for (address, password) in [
        ("olga.smiths", 2),
        ("nobody.smiths", 1),
        ("olga.nowhere", 1),
        ("admin.smiths", 0),
    ] {
        let answer = hub.login(address, password).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{address}");
        assert_eq!(answer.error(), "invalid_login");
    }
    let short_key = hub
        .post(
            "/api/login",
            None,
            json!({ "address": "olga.smiths", "login_key": b64(&[1; 31]) }),
        )
        .await;
    assert_eq!(short_key.status, StatusCode::BAD_REQUEST);
    let devices = hub.get("/api/devices", Some(&olga.token)).await.json();
    let devices = devices["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0]["current"], true);
    assert_eq!(devices[1]["id"], phone.id);
}

#[tokio::test]
async fn failed_sign_ins_slow_down_and_never_lock() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    hub.member(&lib, "ivan", 2).await;
    for _ in 0..4 {
        assert_eq!(hub.login("olga.smiths", 9).await.error(), "invalid_login");
    }
    let slowed = hub.login("olga.smiths", 1).await;
    assert_eq!(slowed.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(slowed.headers[header::RETRY_AFTER], "1");
    // Another address from the same client, and the signed-in device, go on.
    assert_eq!(
        hub.login("ivan.smiths", 2).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    hub.advance(1);
    assert_eq!(hub.login("olga.smiths", 9).await.error(), "invalid_login");
    let longer = hub.login("olga.smiths", 1).await;
    assert_eq!(longer.headers[header::RETRY_AFTER], "2");
    hub.advance(2);
    assert_eq!(
        hub.login("olga.smiths", 1).await.status,
        StatusCode::CREATED
    );
    // The success cleared the address.
    assert_eq!(hub.login("olga.smiths", 9).await.error(), "invalid_login");
}

#[tokio::test]
async fn the_sixth_device_lists_the_devices_and_removes_one_first() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    for _ in 0..4 {
        assert_eq!(
            hub.login("olga.smiths", 1).await.status,
            StatusCode::CREATED
        );
    }
    let sixth = hub.login("olga.smiths", 1).await;
    assert_eq!(sixth.status, StatusCode::CONFLICT);
    assert_eq!(sixth.error(), "device_limit");
    let listed = sixth.json()["devices"].as_array().unwrap().len();
    assert_eq!(listed, 5);
    // Only after the password: a wrong one lists nothing.
    let wrong = hub.login("olga.smiths", 2).await;
    assert_eq!(wrong.error(), "invalid_login");
    assert!(wrong.json().get("devices").is_none());
    let replaced = hub
        .post(
            "/api/login",
            None,
            json!({
                "address": "olga.smiths",
                "login_key": b64(&[1; 32]),
                "remove_device": olga.id,
            }),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::CREATED);
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn changes_that_could_take_the_account_away_ask_the_current_password() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let phone = issued(&hub.login("olga.smiths", 1).await);
    let tablet = issued(&hub.login("olga.smiths", 1).await);

    let bundle = hub.get("/api/bundle", Some(&phone.token)).await.json();
    assert_eq!(bundle["salt"], b64(&[1; 16]));
    assert_eq!(bundle["bundle"], b64(&[1; 40]));
    assert_eq!(bundle["kdf"]["iterations"], 2);
    let rev = bundle["rev"].as_i64().unwrap();

    // A new password, based on the bundle as read.
    let change = |key: u8, rev: i64| {
        hub.post(
            "/api/password",
            Some(&phone.token),
            json!({ "login_key": b64(&[key; 32]), "new": password_body(3), "rev": rev }),
        )
    };
    assert_eq!(change(9, rev).await.error(), "invalid_login");
    // A bundle written by another device since: read it again.
    assert_eq!(change(1, rev - 1).await.error(), "bundle_changed");
    assert_eq!(change(1, rev).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.get("/api/bundle", Some(&phone.token)).await.json()["rev"],
        rev + 1
    );
    assert_eq!(hub.login("olga.smiths", 1).await.error(), "invalid_login");
    assert_eq!(
        hub.login("olga.smiths", 3).await.status,
        StatusCode::CREATED
    );
    // The other devices stay signed in and are told.
    let pulled = hub.get("/api/sync", Some(&olga.token)).await.json();
    assert_eq!(
        pulled["password_changed"],
        json!({ "at": hub.now(), "via": "device", "device": phone.id })
    );

    // Another device and a name: the current password; the own device: nothing.
    let hub = &hub;
    let token = phone.token.clone();
    let remove = |key: Option<u8>, id: i64| {
        let token = token.clone();
        async move {
            let body = match key {
                Some(key) => Body::from(json!({ "login_key": b64(&[key; 32]) }).to_string()),
                None => Body::empty(),
            };
            hub.call_with(
                Method::DELETE,
                &format!("/api/devices/{id}"),
                Some(&token),
                body,
                |r| r.header(header::CONTENT_TYPE, "application/json"),
            )
            .await
        }
    };
    assert_eq!(
        remove(None, tablet.id).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(remove(Some(1), tablet.id).await.error(), "invalid_login");
    assert_eq!(
        remove(Some(3), tablet.id).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        remove(Some(3), tablet.id).await.status,
        StatusCode::NOT_FOUND
    );
    let rename = |key: u8, name: &'static str| {
        hub.post(
            "/api/name",
            Some(&olga.token),
            json!({ "login_key": b64(&[key; 32]), "name": name }),
        )
    };
    // A name is chosen for good, whatever the password (V3 Phase 54).
    for key in [1, 3] {
        let refused = rename(key, "olga_s").await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.error(), "name_fixed");
    }
    assert_eq!(
        hub.login("olga.smiths", 3).await.status,
        StatusCode::CREATED
    );

    // Leaving asks the password; the own device signs out without one.
    let leave = |key: u8| {
        hub.send(
            Method::DELETE,
            "/api/account",
            Some(&olga.token),
            json!({ "login_key": b64(&[key; 32]) }),
        )
    };
    assert_eq!(leave(1).await.error(), "invalid_login");
    assert_eq!(remove(None, phone.id).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.get("/api/sync", Some(&phone.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(leave(3).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED,
        "a left account answers like any unknown token"
    );
    let names: Vec<String> = hub
        .get("/api/library/accounts", Some(&lib.token))
        .await
        .json()["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["admin"]);
}

#[tokio::test]
async fn wrong_current_passwords_slow_the_account_down() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let leave = |key: u8| {
        hub.send(
            Method::DELETE,
            "/api/account",
            Some(&olga.token),
            json!({ "login_key": b64(&[key; 32]) }),
        )
    };
    for _ in 0..4 {
        assert_eq!(leave(9).await.error(), "invalid_login");
    }
    assert_eq!(leave(1).await.status, StatusCode::TOO_MANY_REQUESTS);
    hub.advance(1);
    assert_eq!(leave(1).await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_reset_link_sets_a_new_password_and_keeps_everything_else() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    hub.post(
        "/api/sync",
        Some(&olga.token),
        json!({ "records": [{ "kind": "p", "id": "a1", "data": b64(b"note") }] }),
    )
    .await;
    let secret = hub.invite(&lib, Some(&olga.account)).await;
    let preview = hub
        .post("/api/invites/preview", None, json!({ "secret": secret }))
        .await
        .json();
    assert_eq!(preview["kind"], "reset");
    assert_eq!(preview["name"], "olga");
    hub.advance(60);
    // The name in a reset is ignored: the address stays.
    let reset = hub.redeem(&secret, Some("other"), 5).await;
    assert_eq!(reset.status, StatusCode::CREATED);
    assert_eq!(issued(&reset).account, olga.account);
    assert_eq!(hub.login("olga.smiths", 1).await.error(), "invalid_login");
    assert_eq!(
        hub.login("olga.smiths", 5).await.status,
        StatusCode::CREATED
    );
    let pulled = hub.get("/api/sync", Some(&olga.token)).await.json();
    assert_eq!(pulled["records"].as_array().unwrap().len(), 1);
    assert_eq!(
        pulled["password_changed"],
        json!({ "at": hub.now(), "via": "reset", "device": null })
    );
}

#[tokio::test]
async fn the_library_manages_its_members() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let phone = issued(&hub.login("olga.smiths", 1).await);
    let ivan = hub.member(&lib, "ivan", 2).await;
    let other = hub.library("joneses").await;
    let account = |id: &str| format!("/api/library/accounts/{id}");

    // Another library's token reaches none of them.
    assert_eq!(
        hub.delete(&account(&olga.account), &other.token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        hub.delete(&format!("{}/devices", account(&olga.account)), &other.token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Sign out all devices: the account stays, its devices go.
    let signed_out = hub
        .delete(&format!("{}/devices", account(&olga.account)), &lib.token)
        .await;
    assert_eq!(signed_out.json()["removed"], 2);
    for token in [&olga.token, &phone.token] {
        assert_eq!(
            hub.get("/api/sync", Some(token)).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        hub.login("olga.smiths", 1).await.status,
        StatusCode::CREATED
    );
    // Removing a member deletes the account after the delay (V3 S5, a test of its own
    // below); with no delay at once. The owner is removed only with the library.
    let deleted = hub.delete(&account(&ivan.account), &lib.token).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert!(deleted.json()["delete_at"].is_i64());
    hub.state.hub().expire(hub.now() + 15 * 86_400).unwrap();
    assert_eq!(
        hub.get("/api/sync", Some(&ivan.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(hub.login("ivan.smiths", 2).await.error(), "invalid_login");
    assert_eq!(
        hub.delete(&account(&lib.owner), &lib.token).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        hub.delete(&account("not-an-id"), &lib.token).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_handle_is_corrected_only_before_the_first_use() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let other = hub.library("joneses").await;
    let hub = &hub;
    let change = |token: String, handle: &'static str| async move {
        hub.post(
            "/api/library/handle",
            Some(&token),
            json!({ "handle": handle }),
        )
        .await
    };
    assert_eq!(
        change(lib.token.clone(), "joneses").await.error(),
        "handle_taken"
    );
    assert_eq!(
        change(lib.token.clone(), "smith-family").await.status,
        StatusCode::NO_CONTENT
    );
    // The old handle is free for anyone.
    assert_eq!(
        change(other.token.clone(), "smiths").await.status,
        StatusCode::NO_CONTENT
    );
    // A member's sign-in is the first use: from then on it stays (V3 Phase 54).
    let olga = hub.member(&lib, "olga", 1).await;
    assert_eq!(
        hub.login("olga.smith-family", 1).await.status,
        StatusCode::CREATED
    );
    let fixed = change(lib.token.clone(), "smithies").await;
    assert_eq!(fixed.status, StatusCode::CONFLICT);
    assert_eq!(fixed.error(), "handle_held");
    // So is a publication.
    hub.publish(&other, &pub_id(1), 10).await;
    assert_eq!(
        change(other.token.clone(), "joneses").await.error(),
        "handle_held"
    );
    assert_eq!(
        change(olga.token.clone(), "mine").await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_owners_phone_pairs_and_its_password_is_set_by_the_library() {
    let hub = TestHub::new(|c| c.quotas.max_devices = 2);
    let lib = hub.library("smiths").await;
    let phone = hub.pair_owner(&lib).await;
    assert_eq!(phone.account, lib.owner);
    let account = hub.get("/api/account", Some(&phone.token)).await.json();
    assert_eq!(account["role"], "owner");
    assert_eq!(account["has_password"], false);

    let secret = hub
        .post(
            "/api/pairings",
            Some(&lib.token),
            json!({ "payload": b64(b"slots") }),
        )
        .await
        .json();
    assert_eq!(secret["expires_at"], hub.now() + 600);
    let secret = secret["secret"].as_str().unwrap().to_owned();
    let body = json!({ "secret": secret, "device_name": b64(b"encrypted name") });
    let tablet = hub.post("/api/pair", None, body.clone()).await;
    assert_eq!(tablet.status, StatusCode::CREATED);
    let tablet = issued(&tablet);
    let reused = hub.post("/api/pair", None, body).await;
    assert_eq!(reused.error(), "invalid_secret");
    // At the device limit the phone is told; there is no sixth device flow here.
    let third = hub
        .post(
            "/api/pairings",
            Some(&lib.token),
            json!({ "payload": b64(b"slots") }),
        )
        .await
        .json()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    // At the device limit the new device is shown the devices, with the payload to
    // open their names; the secret stays unspent until it removes one.
    let refused = hub
        .post("/api/pair", None, json!({ "secret": third }))
        .await;
    assert_eq!(refused.error(), "device_limit");
    let refused = refused.json();
    assert_eq!(refused["payload"], b64(b"slots"));
    assert_eq!(refused["devices"].as_array().unwrap().len(), 2);
    assert_eq!(refused["devices"][1]["name"], b64(b"encrypted name"));
    let replaced = hub
        .post(
            "/api/pair",
            None,
            json!({
                "secret": third,
                "remove_device": tablet.id,
                "device_name": b64(b"encrypted name"),
            }),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::CREATED);
    assert_eq!(
        hub.get("/api/account", Some(&tablet.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    let tablet = issued(&replaced);
    let late = hub
        .post(
            "/api/pairings",
            Some(&lib.token),
            json!({ "payload": b64(b"slots") }),
        )
        .await
        .json()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.advance(600);
    assert_eq!(
        hub.post("/api/pair", None, json!({ "secret": late }))
            .await
            .error(),
        "invalid_secret"
    );

    // The library lists and removes the owner's devices without a password.
    let devices = hub
        .get("/api/library/owner/devices", Some(&lib.token))
        .await
        .json();
    let devices = devices["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[1]["name"], b64(b"encrypted name"));
    assert_eq!(
        hub.delete(
            &format!("/api/library/owner/devices/{}", tablet.id),
            &lib.token
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.get("/api/sync", Some(&tablet.token)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // The owner's password and name, set by the library.
    assert_eq!(hub.login("admin.smiths", 6).await.error(), "invalid_login");
    let set = hub
        .send(
            Method::PUT,
            "/api/library/owner/password",
            Some(&lib.token),
            password_body(6),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.login("admin.smiths", 6).await.status,
        StatusCode::CREATED
    );
    let renamed = hub
        .post(
            "/api/library/owner/name",
            Some(&lib.token),
            json!({ "name": "anna" }),
        )
        .await;
    assert_eq!(renamed.error(), "name_fixed");
    assert_eq!(
        hub.get("/api/library/owner/devices", Some(&lib.token))
            .await
            .json()["devices"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(hub.login("admin.smiths", 6).await.error(), "device_limit");
    // The owner cannot leave; a device asks the library for nothing of this.
    let leave = hub
        .send(
            Method::DELETE,
            "/api/account",
            Some(&phone.token),
            json!({ "login_key": b64(&[6; 32]) }),
        )
        .await;
    assert_eq!(leave.status, StatusCode::FORBIDDEN);
    let pulled = hub.get("/api/sync", Some(&phone.token)).await.json();
    assert_eq!(pulled["password_changed"]["via"], "library");
}

#[tokio::test]
async fn the_library_syncs_any_of_its_accounts_by_name() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let other = hub.library("joneses").await;
    let missing = hub
        .post("/api/sync", Some(&lib.token), json!({ "records": [] }))
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    let pushed = hub
        .sync_as(
            &lib,
            &olga.account,
            Some(json!({ "records": [
                { "kind": "library_key", "id": "k1", "data": b64(b"key") },
                { "kind": "delivery", "id": "d1", "data": b64(b"book") },
            ] })),
        )
        .await;
    assert_eq!(pushed.status, StatusCode::OK);
    assert_eq!(pushed.json()["seq"], 2);
    let pulled = hub.get("/api/sync", Some(&olga.token)).await.json();
    assert_eq!(pulled["records"][0]["kind"], "library_key");
    assert_eq!(pulled["records"][0]["data"], b64(b"key"));
    hub.post(
        "/api/sync",
        Some(&olga.token),
        json!({ "records": [{ "kind": "p", "id": "a", "data": b64(b"mine") }] }),
    )
    .await;
    let seen = hub.sync_as(&lib, &olga.account, None).await.json();
    assert_eq!(seen["records"].as_array().unwrap().len(), 3);
    assert!(seen.get("password_changed").is_none());
    // Its own owner account too; never an account of another library.
    assert_eq!(
        hub.sync_as(&lib, &lib.owner, None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        hub.sync_as(&other, &olga.account, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        hub.sync_as(&lib, "garbage", None).await.status,
        StatusCode::NOT_FOUND
    );
    // A device's own account is fixed by its token.
    let own = hub
        .call_with(
            Method::GET,
            "/api/sync",
            Some(&olga.token),
            Body::empty(),
            |r| r.header(ACCOUNT, other.owner.clone()),
        )
        .await
        .json();
    assert_eq!(own["records"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn blobs_round_trip_and_are_deleted_with_their_publication() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let id = pub_id(1);
    let manifest = blob(300, b'm');
    let part = blob(1000, b'p');
    let image = blob(20, b'i');
    for (path, data) in [("manifest", &manifest), ("p/0", &part), ("i/0", &image)] {
        let put = hub
            .put(&format!("/api/pub/{id}/{path}"), &lib.token, data.clone())
            .await;
        assert_eq!(put.status, StatusCode::CREATED, "{path}");
    }
    let replaced = hub
        .put(&format!("/api/pub/{id}/p/0"), &lib.token, part.clone())
        .await;
    assert_eq!(replaced.status, StatusCode::NO_CONTENT);
    for token in [&lib.token, &olga.token] {
        let got = hub.get(&format!("/api/pub/{id}/p/0"), Some(token)).await;
        assert_eq!(got.status, StatusCode::OK);
        assert_eq!(got.body, part);
        assert_eq!(
            got.headers[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(got.headers[header::CACHE_CONTROL], "private, no-store");
    }
    assert_eq!(hub.blob_files(), 3);

    let list = hub.get("/api/pub", Some(&olga.token)).await.json();
    let publications = list["publications"].as_array().unwrap();
    assert_eq!(publications.len(), 1);
    assert_eq!(publications[0]["id"], id.as_str());
    assert_eq!(publications[0]["blobs"], 3);
    let total = manifest.len() + part.len() + image.len();
    assert_eq!(publications[0]["bytes"], total);
    let usage = hub.get("/api/account", Some(&lib.token)).await.json();
    assert_eq!(usage["usage"]["bytes"], total);

    for path in ["p/1", "x/0", "p/01", "../manifest"] {
        let missing = hub
            .get(&format!("/api/pub/{id}/{path}"), Some(&lib.token))
            .await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        hub.get("/api/pub/NOT-AN-ID/manifest", Some(&lib.token))
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let deleted = hub.delete(&format!("/api/pub/{id}"), &lib.token).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.get(&format!("/api/pub/{id}/manifest"), Some(&olga.token))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(hub.blob_files(), 0);
    assert_eq!(
        hub.delete(&format!("/api/pub/{id}"), &lib.token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_library_never_reaches_another_librarys_data() {
    let hub = TestHub::open();
    let owner = hub.library("smiths").await;
    let olga = hub.member(&owner, "olga", 1).await;
    let other = hub.library("joneses").await;
    let stranger = hub.member(&other, "ivan", 2).await;
    let id = pub_id(2);
    let data = blob(100, 1);
    hub.put(
        &format!("/api/pub/{id}/manifest"),
        &owner.token,
        data.clone(),
    )
    .await;
    hub.post(
        "/api/sync",
        Some(&olga.token),
        json!({ "records": [{ "kind": "p", "id": "a1", "data": b64(b"secret") }] }),
    )
    .await;

    for token in [&other.token, &stranger.token] {
        let get = hub
            .get(&format!("/api/pub/{id}/manifest"), Some(token))
            .await;
        assert_eq!(get.status, StatusCode::NOT_FOUND);
        assert_eq!(get.error(), "not_found", "the same answer as a missing id");
        let list = hub.get("/api/pub", Some(token)).await.json();
        assert_eq!(list["publications"], json!([]));
    }
    let put = hub
        .put(&format!("/api/pub/{id}/manifest"), &other.token, blob(5, 9))
        .await;
    assert_eq!(put.status, StatusCode::NOT_FOUND, "never overwritten");
    let put_new_path = hub
        .put(&format!("/api/pub/{id}/p/0"), &other.token, blob(5, 9))
        .await;
    assert_eq!(put_new_path.status, StatusCode::NOT_FOUND);
    assert_eq!(
        hub.delete(&format!("/api/pub/{id}"), &other.token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let sync = hub.get("/api/sync", Some(&stranger.token)).await.json();
    assert_eq!(sync["records"], json!([]));
    assert_eq!(sync["seq"], 0);
    let devices = hub.get("/api/devices", Some(&stranger.token)).await.json();
    assert_eq!(devices["devices"].as_array().unwrap().len(), 1);
    let other_device = hub
        .send(
            Method::DELETE,
            &format!("/api/devices/{}", olga.id),
            Some(&stranger.token),
            json!({ "login_key": b64(&[2; 32]) }),
        )
        .await;
    assert_eq!(
        other_device.status,
        StatusCode::NOT_FOUND,
        "another account's device"
    );

    let still = hub
        .get(&format!("/api/pub/{id}/manifest"), Some(&olga.token))
        .await;
    assert_eq!(still.body, data);
}

#[tokio::test]
async fn quotas_limit_publications_and_bytes_per_library_and_devices_per_account() {
    let hub = TestHub::new(|c| {
        c.quotas.max_publications = 1;
        c.quotas.max_bytes = 1000;
        c.quotas.max_devices = 2;
    });
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let put = |id: String, path: &'static str, len: usize| {
        let token = lib.token.clone();
        let hub = &hub;
        async move {
            hub.put(&format!("/api/pub/{id}/{path}"), &token, blob(len, 0))
                .await
        }
    };
    assert_eq!(
        put(pub_id(1), "manifest", 400).await.status,
        StatusCode::CREATED
    );
    let second = put(pub_id(2), "manifest", 10).await;
    assert_eq!(second.status, StatusCode::FORBIDDEN);
    assert_eq!(second.error(), "quota_exceeded");
    let too_much = put(pub_id(1), "p/0", 700).await;
    assert_eq!(too_much.error(), "quota_exceeded");
    assert_eq!(hub.blob_files(), 1, "a refused blob is not written");
    // Replacing a blob counts only the difference.
    assert_eq!(
        put(pub_id(1), "manifest", 900).await.status,
        StatusCode::NO_CONTENT
    );
    // A member's records count against the library.
    let records = hub
        .post(
            "/api/sync",
            Some(&olga.token),
            json!({ "records": [{ "kind": "p", "id": "p", "data": b64(&[0; 200]) }] }),
        )
        .await;
    assert_eq!(records.error(), "quota_exceeded", "records count too");

    assert_eq!(
        hub.login("olga.smiths", 1).await.status,
        StatusCode::CREATED
    );
    assert_eq!(hub.login("olga.smiths", 1).await.error(), "device_limit");
    // Each account has its own device limit.
    hub.member(&lib, "ivan", 2).await;
    assert_eq!(
        hub.login("ivan.smiths", 2).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn unopened_publications_expire() {
    let hub = TestHub::new(|c| c.limits.publication_expiry_days = 10);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    for byte in [1, 2] {
        hub.publish(&lib, &pub_id(byte), 10).await;
    }
    hub.advance(9 * 86_400);
    // Opening (fetching the manifest) by a member keeps the first one.
    hub.get(
        &format!("/api/pub/{}/manifest", pub_id(1)),
        Some(&olga.token),
    )
    .await;
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 0);
    hub.advance(86_400);
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 1);
    let list = hub.get("/api/pub", Some(&lib.token)).await.json();
    let ids: Vec<&str> = list["publications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [pub_id(1)]);
    assert_eq!(hub.blob_files(), 1);
    // An expired id may be published again (only takedowns are remembered).
    let again = hub.publish(&lib, &pub_id(2), 10).await;
    assert_eq!(again.status, StatusCode::CREATED);
}

/// A copy on a device stays while its book is on the shelf (Phase 31.3): the hub
/// answers `404` for a publication that expired or that its library deleted, and `410`
/// only for an operator's takedown; the served Service Worker keeps (serves) its copy
/// on a `404` and deletes it only on a `410` (the behaviour itself is checked in the
/// browser, `.debug/TESTS/hub_smoke.mjs`).
#[tokio::test]
async fn only_a_takedown_deletes_the_copies_on_the_devices() {
    let hub = TestHub::new(|c| c.limits.publication_expiry_days = 10);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let (expired, deleted, taken) = (pub_id(1), pub_id(2), pub_id(3));
    for id in [&expired, &deleted, &taken] {
        hub.publish(&lib, id, 10).await;
    }
    let manifest = |id: &str| format!("/api/pub/{id}/manifest");
    hub.advance(5 * 86_400);
    for id in [&deleted, &taken] {
        hub.get(&manifest(id), Some(&olga.token)).await;
    }
    hub.advance(5 * 86_400);
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 1);
    let gone = hub.get(&manifest(&expired), Some(&olga.token)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(
        hub.delete(&format!("/api/pub/{deleted}"), &lib.token)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let gone = hub.get(&manifest(&deleted), Some(&olga.token)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let parsed: PublicationId = taken.parse().unwrap();
    assert!(hub.state.hub().takedown(&parsed, hub.now()).unwrap());
    let gone = hub.get(&manifest(&taken), Some(&olga.token)).await;
    assert_eq!(gone.status, StatusCode::GONE);

    for (base, prefix) in [("/", ""), ("/hub", "/hub")] {
        let hub = TestHub::new(|c| c.server.base_path = base.into());
        let sw = String::from_utf8(hub.get(&format!("{prefix}/sw.js"), None).await.body).unwrap();
        // A kept manifest is served at once, the hub asked in the background; only
        // its takedown (`410`) deletes the copies (and tells the open pages), a `404`
        // or a hub out of reach keep them.
        assert!(
            sw.contains(
                "    event.waitUntil(revalidate(request.clone(), cache, key));\n    return cached;"
            ),
            "{sw}"
        );
        assert!(
            sw.contains(
                "  } else if (response.status === 410) {\n    await dropPublication(cache, key);"
            ),
            "{sw}"
        );
        assert!(
            sw.contains(r#"client.postMessage({ type: "taken-down", publication });"#),
            "{sw}"
        );
        assert!(
            !sw.contains("response.status === 404 || response.status === 410"),
            "{sw}"
        );
        assert!(!sw.contains("MANIFEST_WAIT_MS"), "{sw}");
        // The blob cache keeps its name: a new one would drop every copy on every device.
        assert!(sw.contains(r#"const BLOBS = "shelfgauge-blobs";"#), "{sw}");
    }
    // The reader puts the whole book on the device before it opens.
    let reader = String::from_utf8(hub.get("/assets/hub.js", None).await.body).unwrap();
    assert!(
        reader.contains("await downloadBook(book)"),
        "the download step"
    );
    // Opened from the shelf, the book does not wait for the pull (Phase 41.1); a
    // position saved meanwhile waits for it, so the place opened at does not win over
    // a newer one read on another device.
    assert!(!reader.contains("new Promise((resolve) => setTimeout(resolve, 3000))"));
    assert!(reader.contains("await Promise.race([o.pulled, after(OPENING_PULL_WAIT_MS)]);"));
    assert!(reader.contains("const OPENING_PULL_WAIT_MS = 10000;"));
    // Books ahead (Phase 41.2): the limits, Data Saver, never while hidden, and the
    // fonts after the books.
    for part in [
        "const AHEAD_MAX_USAGE = 1e9;",
        "const AHEAD_MAX_BOOK = 50e6;",
        "const AHEAD_MIN_FREE = 200e6;",
        "navigator.connection && navigator.connection.saveData",
        "stop: () => document.hidden",
        r#"postMessage({ type: "keep-fonts" })"#,
    ] {
        assert!(reader.contains(part), "{part} missing in hub.js");
    }
    assert!(
        !reader.contains("saveOffline"),
        "no second pass over the blobs"
    );
    // A book's "from" names its library as it is now (its short address without a
    // name), not the name kept with the book; an empty name taken from the library's
    // keys is a name taken away.
    assert!(reader.contains("`from ${i.library}`"));
    assert!(!reader.contains("`from ${i.instance}`"));
    // Checked out with CRLF on Windows: the multi-line check expects LF.
    let store = String::from_utf8(hub.get("/assets/store.js", None).await.body)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(store.contains(
        "if (typeof value.library_name === \"string\"\n        && (!named || value.key_id > named.key_id)) {"
    ));
}

/// V3 Phase 42 in the reader app (its behaviour is checked by
/// `.debug/TESTS/personal_key_smoke.mjs`, `add_device_smoke.mjs` and
/// `hub_interop.mjs`): what must never change unnoticed.
#[tokio::test]
async fn the_reader_keeps_personal_records_under_the_personal_key() {
    let hub = TestHub::open();
    // Checked out with CRLF on Windows: the multi-line checks expect LF.
    let text = async |name: &str| {
        String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
            .unwrap()
            .replace("\r\n", "\n")
    };
    let store = text("store.js").await;
    for part in [
        r#"export const PERSONAL_KINDS = ["access", "annotation", "contact", "group", "letter", "pin", "position", "shelf_item", "star"];"#,
        r#"createIndex("hub", "hub_id")"#,
        "kind: r.hub_kind || r.kind,",
        r#"await write(p, "shelf_release", deliveryId, {"#,
        r#"crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"])"#,
    ] {
        assert!(store.contains(part), "{part} missing in store.js");
    }
    // The raw keys rest only sealed under the device key.
    assert!(!store.contains("localStorage"));
    let account = text("account.js").await;
    // A reset link's password never seals the personal key (S3): only a new person's
    // invite makes it.
    assert!(account.contains(
        r#"if (preview.kind === "new") {
    // A new person's first device makes the personal key (generation 1)."#
    ));
    assert!(account.contains("login_key: c.base64url(old.login), new: next.body, rev,"));
    assert!(account.contains(r#"const link = `${location.origin}${store.base}/pair#${answer.secret}.${c.base64url(raw)}`;"#));
    let reader = text("hub.js").await;
    // A link's keys are used only by the hub's current app: /pair, /invite and a book
    // link with #pair= switch to a newer version waiting first (found on staging: an
    // older cached reader misread a pairing's one-time key;
    // `.debug/TESTS/pair_update_smoke.mjs`).
    assert!(reader.contains("if (code && !(await newestApp(code))) {"));
    assert!(reader.contains("if (fragment && !(await newestApp(fragment))) {"));
    assert!(reader.contains("if (!found && pairing && !(await newestApp(`pair=${pairing}`,"));
    assert!(
        reader
            .contains("await Promise.race([registration.update().catch(() => {}), after(5000)]);")
    );
    // Your devices as the reading view's lists: one date form everywhere, a device
    // renames only itself, several removed with one password.
    assert!(reader.contains(
        r#"new Intl.DateTimeFormat("en-GB", { day: "numeric", month: "short", year: "numeric" })"#
    ));
    assert!(reader.contains("rename.disabled = !(one && one.d.current);"));
    assert!(reader.contains(r#"["This device", thisDeviceName(p)]"#));
    assert!(account.contains("export async function removeDevices(p, password, ids) {"));
    assert!(account.contains("const response = await store.api(`devices/${p.device}/name`,"));
    // The QR code is made in the browser, from the link alone.
    assert!(reader.contains(r#"wasm.qrSvg(link, "QR code that adds a device")"#));
    assert!(reader.contains("await store.takeOff(p, c.unbase64url(item.content_key));"));
    let crypto = text("crypto.js").await;
    assert!(crypto.contains("export async function sealPersonal("));
    assert!(!crypto.contains("positionId"));
    let bookfile = text("bookfile.js").await;
    assert!(bookfile.contains("const CONTAINER_VERSION = 3;"));
}

#[tokio::test]
async fn expiry_is_off_by_default() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    hub.member(&lib, "olga", 1).await;
    hub.publish(&lib, &pub_id(1), 10).await;
    hub.advance(10_000 * 86_400);
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap(), (0, 0));
}

#[tokio::test]
async fn taken_down_publications_are_gone_for_good() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let id = pub_id(5);
    hub.publish(&lib, &id, 10).await;
    let parsed: PublicationId = id.parse().unwrap();
    assert!(hub.state.hub().takedown(&parsed, hub.now()).unwrap());
    assert_eq!(hub.blob_files(), 0);
    let get = hub
        .get(&format!("/api/pub/{id}/manifest"), Some(&lib.token))
        .await;
    assert_eq!(get.status, StatusCode::GONE);
    assert_eq!(get.error(), "taken_down");
    let put = hub.publish(&lib, &id, 10).await;
    assert_eq!(put.status, StatusCode::GONE);
    assert!(!hub.state.hub().takedown(&parsed, hub.now()).unwrap());
    let libraries = hub.state.hub().libraries().unwrap();
    assert_eq!(libraries.len(), 1);
    assert_eq!(libraries[0].usage.publications, 0);
}

#[tokio::test]
async fn sync_orders_changes_and_pages_with_since() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let phone = hub.pair_owner(&lib).await;
    let pushed = hub
        .sync_as(
            &lib,
            &lib.owner,
            Some(json!({ "records": [
                { "kind": "p", "id": "s1", "data": b64(b"shelf") },
                { "kind": "p", "id": "a1", "data": b64(b"one") },
                { "kind": "p", "id": "a2", "data": b64(b"two") },
                { "kind": "p", "id": "p1", "data": b64(b"pos") },
            ] })),
        )
        .await;
    assert_eq!(pushed.status, StatusCode::OK);
    assert_eq!(pushed.json(), json!({ "seqs": [1, 2, 3, 4], "seq": 4 }));

    let page = hub
        .get("/api/sync?since=0&limit=3", Some(&phone.token))
        .await
        .json();
    assert_eq!(page["more"], true);
    assert_eq!(page["seq"], 3);
    let ids: Vec<&str> = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["s1", "a1", "a2"]);
    assert_eq!(page["records"][1]["data"], b64(b"one"));
    assert_eq!(page["records"][1]["updated_at"], hub.now());
    let rest = hub
        .get("/api/sync?since=3&limit=3", Some(&phone.token))
        .await
        .json();
    assert_eq!(rest["more"], false);
    assert_eq!(rest["seq"], 4);
    assert_eq!(rest["records"].as_array().unwrap().len(), 1);

    // An update moves the record to the end; a deletion is a tombstone.
    hub.post(
        "/api/sync",
        Some(&phone.token),
        json!({ "records": [
            { "kind": "p", "id": "a1", "data": b64(b"edited") },
            { "kind": "p", "id": "a2", "data": null },
        ] }),
    )
    .await;
    let after = hub
        .get("/api/sync?since=4", Some(&phone.token))
        .await
        .json();
    assert_eq!(after["seq"], 6);
    assert_eq!(
        after["records"],
        json!([
            { "kind": "p", "id": "a1", "seq": 5, "data": b64(b"edited"), "updated_at": hub.now() },
            { "kind": "p", "id": "a2", "seq": 6, "data": null, "updated_at": hub.now() },
        ])
    );
    let all = hub.sync_as(&lib, &lib.owner, None).await.json();
    assert_eq!(
        all["records"].as_array().unwrap().len(),
        4,
        "one row per record"
    );
    let ahead = hub
        .get("/api/sync?since=100", Some(&phone.token))
        .await
        .json();
    assert_eq!(
        (ahead["seq"].clone(), ahead["more"].clone()),
        (json!(100), json!(false))
    );
    assert_eq!(
        hub.get("/api/sync?since=x", Some(&phone.token))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

/// A push based on an older version than the hub's is refused record by record, and
/// says nothing about any other account (V3 Phase 53.6).
#[tokio::test]
async fn a_late_push_does_not_replace_a_newer_record() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let ivan = hub.member(&lib, "ivan", 2).await;
    let push = async |token: &str, records: Value| {
        let answer = hub
            .post("/api/sync", Some(token), json!({ "records": records }))
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        answer.json()
    };
    let first = json!([{ "kind": "p", "id": "n", "data": b64(b"one"), "base": 0 }]);
    let start = push(&olga.token, first.clone()).await["seq"]
        .as_i64()
        .unwrap();
    // The answer lost and the push repeated: the same number.
    assert_eq!(
        push(&olga.token, first).await,
        json!({ "seqs": [start], "seq": start })
    );
    // Another device edited it; a late push of the older version with a new record.
    let newer = json!([{ "kind": "p", "id": "n", "data": b64(b"two"), "base": start }]);
    push(&olga.token, newer).await;
    let late = json!([
        { "kind": "p", "id": "n", "data": b64(b"late"), "base": start },
        { "kind": "p", "id": "m", "data": b64(b"new"), "base": start },
    ]);
    assert_eq!(
        push(&olga.token, late.clone()).await,
        json!({ "seqs": [null, start + 2], "seq": start + 2 })
    );
    let alone = json!([late[0].clone()]);
    assert_eq!(
        push(&olga.token, alone).await,
        json!({ "seqs": [null], "seq": null })
    );
    let pulled = hub
        .get(&format!("/api/sync?since={start}"), Some(&olga.token))
        .await
        .json();
    assert_eq!(pulled["records"][0]["data"], b64(b"two"));
    assert_eq!(pulled["seq"], start + 2);
    // The same id in another account is another record: nothing to refuse there.
    let other = json!([{ "kind": "p", "id": "n", "data": b64(b"his"), "base": 0 }]);
    assert!(push(&ivan.token, other).await["seqs"][0].is_i64());
    // A 0.27 client sends no base: applied as before, with a number even for the same
    // bytes (it reads `seq` as a number).
    let old = json!([{ "kind": "p", "id": "n", "data": b64(b"two") }]);
    assert_eq!(push(&olga.token, old).await["seq"], start + 3);
}

#[tokio::test]
async fn sync_rejects_malformed_records() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let device = hub.member(&lib, "olga", 1).await;
    let push = |records: Value| {
        hub.post(
            "/api/sync",
            Some(&device.token),
            json!({ "records": records }),
        )
    };
    for (records, error) in [
        (
            json!([{ "kind": "note", "id": "a", "data": null }]),
            "bad_request",
        ),
        (
            json!([{ "kind": "p", "id": "a/b", "data": null }]),
            "bad_request",
        ),
        (
            json!([{ "kind": "p", "id": "", "data": null }]),
            "bad_request",
        ),
        (
            json!([{ "kind": "p", "id": "a", "data": "!!" }]),
            "bad_request",
        ),
        (
            json!([{ "kind": "p", "id": "a", "extra": 1 }]),
            "bad_request",
        ),
        (
            json!([{ "kind": "p", "id": "a", "data": null, "base": -1 }]),
            "bad_request",
        ),
    ] {
        let answer = push(records.clone()).await;
        assert_eq!(answer.error(), error, "{records}");
    }
    let many: Vec<Value> = (0..501)
        .map(|i| json!({ "kind": "p", "id": format!("a{i}"), "data": null }))
        .collect();
    assert_eq!(
        push(json!(many)).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let big = b64(&vec![0; 1024 * 1024 + 1]);
    let answer = push(json!([{ "kind": "p", "id": "a", "data": big }])).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    // Nothing of a refused batch is stored.
    let sync = hub.get("/api/sync", Some(&device.token)).await.json();
    assert_eq!(sync["seq"], 0);
}

#[tokio::test]
async fn bodies_are_limited_per_route() {
    let hub = TestHub::new(|c| c.limits.max_blob_bytes = 2048);
    let lib = hub.library("smiths").await;
    let id = pub_id(3);
    let too_big = hub
        .put(&format!("/api/pub/{id}/p/0"), &lib.token, blob(2048, 0))
        .await;
    assert_eq!(too_big.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_big.error(), "too_large");
    let fits = hub
        .put(
            &format!("/api/pub/{id}/p/0"),
            &lib.token,
            blob(2048 - 16, 0),
        )
        .await;
    assert_eq!(fits.status, StatusCode::CREATED);
    for malformed in [vec![], vec![0, 1, 2], blob(20, 0)[..20].to_vec(), {
        let mut wrong_version = blob(20, 0);
        wrong_version[1] = 9;
        wrong_version
    }] {
        let answer = hub
            .put(&format!("/api/pub/{id}/p/1"), &lib.token, malformed)
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    }
    let long_name = b64(&vec![0; 64 * 1024]);
    let answer = hub
        .post(
            "/api/login",
            None,
            json!({ "address": "olga.smiths", "login_key": b64(&[0; 32]), "device_name": long_name }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    let big_payload = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(&vec![0; 8193]) }),
        )
        .await;
    assert_eq!(big_payload.status, StatusCode::PAYLOAD_TOO_LARGE);
    let answer = hub
        .call_with(
            Method::POST,
            "/api/libraries",
            None,
            Body::from("{not json"),
            |r| r.header(header::CONTENT_TYPE, "application/json"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(
        !String::from_utf8_lossy(&answer.body).contains("not json"),
        "the body is not echoed"
    );
}

#[tokio::test]
async fn blobs_and_pushes_have_larger_limits_than_json_routes() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let part = hub
        .put(
            &format!("/api/pub/{}/p/0", pub_id(6)),
            &lib.token,
            blob(200 * 1024, 0),
        )
        .await;
    assert_eq!(part.status, StatusCode::CREATED);
    let record = b64(&vec![0; 300 * 1024]);
    let pushed = hub
        .sync_as(
            &lib,
            &lib.owner,
            Some(json!({ "records": [{ "kind": "p", "id": "a", "data": record }] })),
        )
        .await;
    assert_eq!(pushed.status, StatusCode::OK);
    let pairing = hub
        .call_with(
            Method::POST,
            "/api/pairings",
            Some(&lib.token),
            Body::from(vec![b' '; 65 * 1024]),
            |r| r.header(header::CONTENT_TYPE, "application/json"),
        )
        .await;
    assert_eq!(
        pairing.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "pairings are a JSON route"
    );
}

#[tokio::test]
async fn requests_are_rate_limited() {
    let hub = TestHub::new(|c| {
        c.limits.requests_per_minute = 2;
        c.limits.public_requests_per_hour = 2;
        // A challenge would be one more request without a token.
        c.libraries.registration_pow = 0;
    });
    let lib = hub.library("smiths").await;
    for _ in 0..2 {
        assert_eq!(
            hub.get("/api/pub", Some(&lib.token)).await.status,
            StatusCode::OK
        );
    }
    let limited = hub.get("/api/pub", Some(&lib.token)).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.headers[header::RETRY_AFTER], "30");
    // Without a token: one budget for all loopback peers (a proxy on this machine);
    // the two libraries took it.
    let other = hub.library("joneses").await;
    let secret = hub.invite(&other, None).await;
    let olga = hub.redeem(&secret, Some("olga"), 1).await;
    assert_eq!(olga.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(olga.error(), "rate_limited");
    // The info route is not limited.
    assert_eq!(hub.get("/api/info", None).await.status, StatusCode::OK);
}

#[tokio::test]
async fn devices_and_the_library_token_have_separate_buckets() {
    let hub = TestHub::new(|c| c.limits.requests_per_minute = 2);
    let lib = hub.library("smiths").await;
    // The invite takes one request of the library's token.
    let olga = hub.member(&lib, "olga", 1).await;
    assert_eq!(
        hub.get("/api/pub", Some(&lib.token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        hub.get("/api/pub", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    assert_eq!(
        hub.get("/api/pub", Some(&lib.token)).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn open_registration_limits_new_libraries_per_address() {
    let hub = TestHub::new(|c| {
        c.server.trusted_proxies = vec!["127.0.0.1".into()];
        c.libraries.new_libraries_per_address_per_day = 2;
        c.libraries.registration_pow = 0;
    });
    let create = |client: &'static str, handle: &'static str| {
        let body = json!({ "handle": handle, "owner_name": "admin" });
        hub.call_with(
            Method::POST,
            "/api/libraries",
            None,
            Body::from(body.to_string()),
            move |r| {
                r.header(header::CONTENT_TYPE, "application/json")
                    .header("x-forwarded-for", client)
            },
        )
    };
    // A refused request (a bad body) does not count.
    let bad = hub
        .call_with(
            Method::POST,
            "/api/libraries",
            None,
            Body::from("{}"),
            |r| {
                r.header(header::CONTENT_TYPE, "application/json")
                    .header("x-forwarded-for", "192.0.2.1")
            },
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(create("192.0.2.1", "aaa").await.status, StatusCode::CREATED);
    assert_eq!(create("192.0.2.1", "bbb").await.status, StatusCode::CREATED);
    let third = create("192.0.2.1", "ccc").await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(third.error(), "library_limit");
    assert_eq!(third.headers[header::RETRY_AFTER], "86400");
    assert_eq!(create("192.0.2.2", "ddd").await.status, StatusCode::CREATED);
    // IPv6: one /64 is one client.
    assert_eq!(
        create("2001:db8::1", "eee").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        create("2001:db8::2", "fff").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        create("2001:db8::3", "ggg").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        create("2001:db8:0:1::1", "hhh").await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn members_joining_from_one_address_are_not_counted_as_new_libraries() {
    let hub = TestHub::new(|c| c.libraries.new_libraries_per_address_per_day = 1);
    let lib = hub.library("smiths").await;
    for name in ["olga", "ivan", "anna"] {
        hub.member(&lib, name, 1).await;
        let address = format!("{name}.smiths");
        assert_eq!(hub.login(&address, 1).await.status, StatusCode::CREATED);
    }
    assert_eq!(
        hub.try_create_library(None, "joneses").await.error(),
        "library_limit"
    );
}

#[tokio::test]
async fn invite_codes_are_not_counted_per_address() {
    let hub = TestHub::new(|c| {
        c.libraries.registration = Registration::Invite;
        c.libraries.new_libraries_per_address_per_day = 1;
    });
    for handle in ["one", "two", "three"] {
        let (code, _) = hub.state.hub().invite(hub.now()).unwrap();
        let answer = hub.try_create_library(Some(code.as_str()), handle).await;
        assert_eq!(answer.status, StatusCode::CREATED);
    }
}

#[tokio::test]
async fn a_full_hub_refuses_new_data_and_says_so() {
    let hub = TestHub::new(|c| c.limits.max_total_bytes = Auto::Value(1000));
    assert_eq!(hub.get("/api/info", None).await.json()["accepting"], true);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let put = |path: &'static str, len: usize| {
        let token = lib.token.clone();
        let hub = &hub;
        async move {
            hub.put(
                &format!("/api/pub/{}/{path}", pub_id(1)),
                &token,
                blob(len, 0),
            )
            .await
        }
    };
    assert_eq!(put("manifest", 900).await.status, StatusCode::CREATED);
    assert_eq!(put("p/0", 200).await.error(), "hub_full");
    let full = hub
        .post(
            "/api/sync",
            Some(&olga.token),
            json!({ "records": [{ "kind": "p", "id": "p", "data": b64(&[0; 200]) }] }),
        )
        .await;
    assert_eq!(full.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(full.error(), "hub_full");
    assert_eq!(hub.blob_files(), 1, "a refused blob is not written");
    // A new state for the info route (its answer is cached for a minute); the smallest
    // test blob takes 32 bytes with its framing, so the hub is then exactly full.
    let again = TestHub::new(|c| c.limits.max_total_bytes = Auto::Value(32));
    let lib = again.library("smiths").await;
    again.publish(&lib, &pub_id(1), 10).await;
    assert_eq!(
        again.get("/api/info", None).await.json()["accepting"],
        false
    );
}

#[tokio::test]
async fn a_library_quota_replaces_the_hub_value() {
    let hub = TestHub::new(|c| c.quotas.max_publications = 1);
    let lib = hub.library("smiths").await;
    let first = hub.state.hub().libraries().unwrap()[0].id;
    let own = shelfgauge::hub::LibraryQuotas {
        max_publications: Some(2),
        max_bytes: Some(5000),
    };
    assert!(hub.state.hub().set_library_quotas(first, &own).unwrap());
    for n in [1, 2] {
        let answer = hub.publish(&lib, &pub_id(n), 10).await;
        assert_eq!(answer.status, StatusCode::CREATED);
    }
    let third = hub.publish(&lib, &pub_id(3), 10).await;
    assert_eq!(third.error(), "quota_exceeded");
    let account = hub.get("/api/account", Some(&lib.token)).await.json();
    assert_eq!(account["quotas"]["max_publications"], 2);
    assert_eq!(account["quotas"]["max_bytes"], 5000);
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["quotas"]["max_publications"], 1, "the hub's defaults");
}

/// Phase A, decision 9: load shedding by the measured wait for the database. Over
/// `shed_wait_ms` (500 by default) a device's reads and an outsider's get `503 busy`
/// with `Retry-After`, while syncs, held calls, writes and the library's own requests
/// go on; after a calm spell it stops.
#[tokio::test]
async fn the_hub_sheds_load_when_requests_wait_for_the_database() {
    let hub = TestHub::open();
    assert_eq!(hub.state.config().limits.shed_wait_ms, 500);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let slow = |hub: &TestHub, ms: u64| {
        for _ in 0..30 {
            hub.state.note_db_wait(std::time::Duration::from_millis(ms));
        }
    };
    // Under the threshold: reads go on.
    slow(&hub, 400);
    assert_eq!(
        hub.get("/api/pub", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    let since = hub.get("/api/sync?since=0", Some(&olga.token)).await.json()["seq"]
        .as_i64()
        .unwrap();
    // Over it: a device's read is refused, its sync and push go on, a held call is
    // held, the library's own requests go on too.
    slow(&hub, 900);
    let busy = hub.get("/api/pub", Some(&olga.token)).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.error(), "busy");
    assert_eq!(busy.headers["retry-after"], "5");
    slow(&hub, 900);
    assert_eq!(
        hub.get("/api/sync?since=0", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    slow(&hub, 900);
    let (held, took) = timed(hub.get(
        &format!("/api/sync?since={since}&wait=1"),
        Some(&olga.token),
    ))
    .await;
    assert_eq!(held.status, StatusCode::OK);
    assert!(took >= SECOND, "held while shedding: {took:?}");
    slow(&hub, 900);
    let pushed = hub
        .sync_as(
            &lib,
            &olga.account,
            Some(json!({ "records": [{ "kind": "book_request", "id": "r1", "data": null }] })),
        )
        .await;
    assert_eq!(pushed.status, StatusCode::OK);
    slow(&hub, 900);
    for uri in ["/api/library/state", "/api/catalog", "/api/account"] {
        assert_eq!(
            hub.get(uri, Some(&lib.token)).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
    slow(&hub, 900);
    assert_eq!(hub.get("/api/info", None).await.status, StatusCode::OK);
    slow(&hub, 900);
    assert_eq!(
        hub.get("/api/libraries/challenge", None).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Counted for `hub status`.
    hub.state.write_status().unwrap();
    let dir = hub.dir.path();
    let _lock = shelfgauge::hub::PidLock::acquire(dir).unwrap();
    hub.state.write_status().unwrap();
    let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
    assert!(
        report.warnings.iter().any(|w| w.contains("shed load")),
        "{:?}",
        report.warnings
    );
    // The waits fall; after the calm spell the reads are served again.
    for _ in 0..30 {
        hub.state.note_db_wait(std::time::Duration::ZERO);
    }
    hub.advance(shelfgauge::hub::shed::CALM_SECS);
    hub.state.note_db_wait(std::time::Duration::ZERO);
    assert_eq!(
        hub.get("/api/pub", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    // The reader takes `busy` as the hub out of reach for a moment, quietly.
    let store = String::from_utf8(hub.get("/assets/store.js", None).await.body).unwrap();
    for part in [
        "export class Busy extends Unreachable {",
        r#"if (code === "busy") {"#,
        r#"Number(response.headers.get("Retry-After")) || 5"#,
    ] {
        assert!(store.contains(part), "{part} missing in store.js");
    }
}

/// The reader's `store.api` passes the hub's own refusals for a while (`503` with
/// its JSON, such as `mail_paused`) to their callers, which tell the person; before,
/// every 5xx became `Unreachable` and the texts for `mail_paused` were never shown.
/// Only `busy` and a 503 without the hub's JSON (a proxy, a hub that is down) are
/// the hub out of reach.
#[tokio::test]
async fn the_reader_shows_the_hubs_own_refusals_for_a_while() {
    let hub = TestHub::open();
    let text = async |name: &str| {
        String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
            .unwrap()
            .replace("\r\n", "\n")
    };
    let store = text("store.js").await;
    let busy = store.find(r#"if (code === "busy") {"#).expect("busy");
    let passed = store[busy..]
        .find("if (code) {\n      // The hub's own refusal")
        .expect("own refusal");
    let unreachable = store[busy..]
        .find("if (response.status >= 500) {\n    throw new Unreachable(")
        .expect("unreachable");
    assert!(
        passed < unreachable,
        "the hub's refusals are passed on before the 5xx rule"
    );
    for (name, part) in [
        ("mail.js", r#"case "mail_paused":"#),
        ("access.js", r#"case "mail_paused":"#),
    ] {
        assert!(text(name).await.contains(part), "{part} missing in {name}");
    }
    // The hub's side (`503 mail_paused` with its JSON and `Retry-After`) is checked
    // with the operator's mail pause.
}

/// Phase A, decision 3: the routes that only read are served by read-only
/// connections. Their hourly and daily marks (`last_seen_at`, a day online, a
/// publication opened) are kept for the minute's write, so after hours without a call
/// they still answer, and the marks arrive with the write.
#[tokio::test]
async fn reads_after_hours_write_nothing_until_the_minute() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let id = pub_id(1);
    assert_eq!(hub.publish(&lib, &id, 10).await.status, StatusCode::CREATED);
    hub.advance(2 * 3600 + DAY);
    for uri in [
        "/api/account".to_owned(),
        "/api/sync".to_owned(),
        "/api/pub".to_owned(),
        "/api/devices".to_owned(),
        format!("/api/pub/{id}/manifest"),
    ] {
        let answer = hub.get(&uri, Some(&olga.token)).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
    }
    for uri in [
        "/api/account",
        "/api/library/pending",
        "/api/library/state",
        "/api/catalog",
        "/api/library/accounts",
    ] {
        let answer = hub.get(uri, Some(&lib.token)).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
    }
    let before = hub.state.hub().libraries().unwrap()[0].last_seen_at;
    assert!(before < hub.now(), "not written yet");
    hub.state.hub().flush_seen().unwrap();
    let after = hub.state.hub().libraries().unwrap()[0].last_seen_at;
    assert_eq!(after, hub.now(), "written with the minute");
}

/// Phase A, decision 5: the marks of calls are kept in memory and written once a
/// minute; expiry writes them first, so a member who used the hub within the last
/// minute is never deleted as idle.
#[tokio::test]
async fn expiry_sees_a_call_of_the_last_minute() {
    let hub = TestHub::new(|c| c.libraries.expiry_days = 30);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    hub.advance(29 * DAY);
    hub.get("/api/account", Some(&lib.token)).await;
    hub.get("/api/sync", Some(&olga.token)).await;
    // Two days on, without the minute's write in between.
    hub.clock.fetch_add(2 * DAY, Ordering::Relaxed);
    hub.state.hub().expire(hub.now()).unwrap();
    assert_eq!(
        hub.get("/api/account", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    // Without a call, the next sweep after the expiry days deletes her.
    hub.advance(31 * DAY);
    hub.get("/api/account", Some(&lib.token)).await;
    hub.state.hub().expire(hub.now()).unwrap();
    assert_eq!(
        hub.get("/api/account", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn deleted_and_idle_libraries_and_members_lose_everything() {
    let hub = TestHub::new(|c| c.libraries.expiry_days = 30);
    let idle = hub.library("idle").await;
    let kept = hub.library("kept").await;
    let olga = hub.member(&kept, "olga", 1).await;
    let ivan = hub.member(&kept, "ivan", 2).await;
    let gone = hub.library("gone").await;
    let gone_member = hub.member(&gone, "anna", 3).await;
    hub.publish(&idle, &pub_id(1), 10).await;
    hub.publish(&gone, &pub_id(2), 10).await;
    assert_eq!(hub.blob_files(), 2);
    // The library deletes itself.
    assert_eq!(
        hub.delete("/api/library", &gone.token).await.status,
        StatusCode::NO_CONTENT
    );
    for token in [&gone.token, &gone_member.token] {
        assert_eq!(
            hub.get("/api/pub", Some(token)).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(hub.blob_files(), 1);
    assert_eq!(
        hub.try_create_library(None, "gone").await.error(),
        "handle_taken",
        "the handle of a deleted library that was used is held"
    );
    // The library token keeps the library and its owner, but no member; a member's
    // own device keeps them.
    hub.advance(20 * 86_400);
    hub.get("/api/account", Some(&kept.token)).await;
    hub.get("/api/sync", Some(&ivan.token)).await;
    hub.advance(10 * 86_400);
    let ids: Vec<i64> = hub
        .state
        .hub()
        .libraries()
        .unwrap()
        .iter()
        .map(|l| l.id)
        .collect();
    // `idle` goes; one member of `kept` goes.
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap(), (0, 2));
    assert_eq!(hub.state.hub().libraries().unwrap().len(), ids.len() - 1);
    assert_eq!(
        hub.get("/api/pub", Some(&idle.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    for token in [&kept.token, &ivan.token] {
        assert_eq!(
            hub.get("/api/pub", Some(token)).await.status,
            StatusCode::OK
        );
    }
    assert_eq!(hub.blob_files(), 0);
    let kept_id = hub.state.hub().libraries().unwrap()[0].id;
    assert!(hub.state.hub().delete_library(kept_id, hub.now()).unwrap());
    assert!(!hub.state.hub().delete_library(kept_id, hub.now()).unwrap());
    assert_eq!(
        hub.get("/api/sync", Some(&ivan.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn a_hub_of_v2_does_not_start_on_its_old_database() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hub.toml"), "").unwrap();
    // A V2 hub's database (0.21–0.25: schema version 5, no application id).
    {
        let conn = rusqlite::Connection::open(dir.path().join("hub.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE libraries (id INTEGER PRIMARY KEY);
             INSERT INTO libraries (id) VALUES (1);
             PRAGMA user_version = 5;",
        )
        .unwrap();
    }
    let err = Hub::open(dir.path(), false).unwrap_err();
    assert!(matches!(err, HubError::OtherDatabase), "{err}");
    let message = err.to_string();
    assert!(message.contains("empty data directory"), "{message}");
}

#[tokio::test]
async fn a_trusted_proxy_gives_each_client_its_own_budget() {
    let hub = TestHub::new(|c| {
        c.server.trusted_proxies = vec!["127.0.0.1".into()];
        c.limits.public_requests_per_hour = 1;
    });
    let pair = |forwarded: Option<&'static str>| {
        hub.call_with(
            Method::POST,
            "/api/pair",
            None,
            Body::from(json!({ "secret": "x" }).to_string()),
            move |r| {
                let r = r.header(header::CONTENT_TYPE, "application/json");
                match forwarded {
                    Some(value) => r.header("x-forwarded-for", value),
                    None => r,
                }
            },
        )
    };
    let status = |answer: Answer| answer.status;
    assert_eq!(status(pair(Some("192.0.2.1")).await), StatusCode::FORBIDDEN);
    assert_eq!(
        status(pair(Some("192.0.2.1")).await),
        StatusCode::TOO_MANY_REQUESTS
    );
    // A value the client sent itself is left of the one the proxy appended.
    assert_eq!(
        status(pair(Some("192.0.2.2, 192.0.2.1")).await),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(status(pair(Some("192.0.2.2")).await), StatusCode::FORBIDDEN);
    // Without a usable value: the shared budget, not the proxy's address.
    assert_eq!(status(pair(None).await), StatusCode::FORBIDDEN);
    assert_eq!(
        status(pair(Some("garbage")).await),
        StatusCode::TOO_MANY_REQUESTS
    );
}

/// Two pairing attempts from a loopback peer with the given `X-Forwarded-For` values,
/// on a hub with one public request per hour: their statuses.
async fn pair_twice(edit: impl FnOnce(&mut HubConfig), values: [&str; 2]) -> [StatusCode; 2] {
    let hub = TestHub::new(|c| {
        c.limits.public_requests_per_hour = 1;
        edit(c);
    });
    let mut statuses = [StatusCode::OK; 2];
    for (status, value) in statuses.iter_mut().zip(values) {
        *status = hub
            .call_with(
                Method::POST,
                "/api/pair",
                None,
                Body::from(json!({ "secret": "x" }).to_string()),
                |r| {
                    r.header(header::CONTENT_TYPE, "application/json")
                        .header("x-forwarded-for", value)
                },
            )
            .await
            .status;
    }
    statuses
}

/// By default loopback is a trusted proxy (Caddy or the ngrok agent on the hub's
/// machine): each forwarded client has its own budget without a line in hub.toml.
#[tokio::test]
async fn loopback_is_a_trusted_proxy_by_default() {
    assert_eq!(
        HubConfig::default().server.trusted_proxies,
        ["127.0.0.1", "::1"]
    );
    assert_eq!(
        pair_twice(|_| {}, ["192.0.2.1", "192.0.2.2"]).await,
        [StatusCode::FORBIDDEN, StatusCode::FORBIDDEN]
    );
    assert_eq!(
        pair_twice(|_| {}, ["192.0.2.1", "192.0.2.1"]).await,
        [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS]
    );
}

/// An explicit `trusted_proxies = []` trusts no peer: forwarded values of the loopback
/// peer are ignored and all its clients share one budget.
#[tokio::test]
async fn forwarded_values_of_an_untrusted_peer_are_ignored() {
    assert_eq!(
        pair_twice(
            |c| c.server.trusted_proxies.clear(),
            ["192.0.2.1", "192.0.2.2"]
        )
        .await,
        [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS]
    );
}

/// `deploy/hub/hub.toml.example` stays a valid hub.toml with no unknown keys, the
/// loopback proxies of the default and the public-hub limits of docs/HUB.md.
#[test]
fn the_example_hub_toml_is_valid() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/hub/hub.toml.example");
    let text = std::fs::read_to_string(&path).unwrap();
    let config = HubConfig::from_toml(&text, &path).unwrap();
    assert_eq!(config.server, {
        let mut server = HubConfig::default().server;
        server.allowed_hosts = vec!["hub.example.org".into()];
        server
    });
    assert_eq!(config.libraries.registration, Registration::Invite);
    assert_ne!(config.libraries.max_libraries, 0);
    assert_ne!(config.limits.max_total_bytes, Auto::Value(0));
    // It lists every setting.
    let listed = shelfgauge::hub::config::keys_in(&text);
    let all: std::collections::BTreeSet<String> =
        config.settings().into_iter().map(|(k, _)| k).collect();
    assert_eq!(listed, all);
    assert!(config.warnings().is_empty());
}

/// One GET against a hub opened in `dir` with `config`.
async fn get_from(dir: &std::path::Path, config: HubConfig, uri: &str) -> Answer {
    let hub = Hub::with_config(dir, config).unwrap();
    let app = shelfgauge::hub::router(HubState::new(hub))
        .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
    let request = Request::builder()
        .uri(uri)
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    Answer {
        status: response.status(),
        headers: response.headers().clone(),
        body: response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    }
}

#[tokio::test]
async fn the_terms_page_shows_the_operators_text_escaped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("terms.txt"),
        "Books stay encrypted.\r\nWe cannot read them.\n\n<script>alert(1)</script> & more\n",
    )
    .unwrap();
    let mut config = HubConfig::default();
    config.operator.name = "Example <hub>".into();
    config.operator.contact = "abuse@example.org".into();
    config.server.base_path = "/hub".into();
    config.validate().unwrap();
    let page = get_from(dir.path(), config.clone(), "/hub/terms").await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-cache");
    let html = String::from_utf8(page.body).unwrap();
    assert!(
        html.contains("<p>Books stay encrypted.\nWe cannot read them.</p>"),
        "{html}"
    );
    assert!(
        html.contains("&#60;script&#62;alert(1)&#60;/script&#62; &#38; more"),
        "{html}"
    );
    assert!(!html.contains("<script>alert"), "{html}");
    assert!(html.contains("Example &#60;hub&#62;"), "{html}");
    assert!(
        html.contains(r#"href="mailto:abuse@example.org""#),
        "{html}"
    );
    assert!(
        !html.contains("assets/hub.js"),
        "the page runs without the app"
    );
    let info = get_from(dir.path(), config, "/hub/api/info").await.json();
    assert_eq!(info["operator"]["name"], "Example <hub>");
    assert_eq!(info["operator"]["contact"], "abuse@example.org");
    assert_eq!(info["operator"]["terms"], true);

    let empty = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.operator.contact = "javascript:alert(1)".into();
    let page = get_from(empty.path(), config.clone(), "/terms").await;
    let html = String::from_utf8(page.body).unwrap();
    assert!(html.contains("This hub has no terms of use."), "{html}");
    assert!(
        !html.contains("href=\"javascript"),
        "only mailto and https links: {html}"
    );
    let info = get_from(empty.path(), config.clone(), "/api/info")
        .await
        .json();
    assert_eq!(info["operator"]["terms"], false);
    assert_eq!(info["operator"]["name"], "");
    assert!(!html.contains("Sharing between libraries"), "{html}");

    // A hub that shares books between libraries (V3 Phase 52) says what it means.
    config.lending.outsiders = true;
    let html = String::from_utf8(get_from(empty.path(), config, "/terms").await.body).unwrap();
    assert!(
        html.contains("<h2>Sharing between libraries</h2>"),
        "{html}"
    );
    assert!(html.contains("The library that shares a book is responsible for it."));
}

#[test]
fn a_terms_file_too_large_or_not_text_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("terms.txt");
    std::fs::write(&path, vec![b'a'; 64 * 1024 + 1]).unwrap();
    assert!(Hub::with_config(dir.path(), HubConfig::default()).is_err());
    std::fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(Hub::with_config(dir.path(), HubConfig::default()).is_err());
    std::fs::write(&path, " \n").unwrap();
    let hub = Hub::with_config(dir.path(), HubConfig::default()).unwrap();
    assert_eq!(hub.terms(), None, "only whitespace is no terms");
}

#[tokio::test]
async fn unknown_hosts_are_rejected() {
    let hub = TestHub::new(|c| c.server.allowed_hosts = vec!["hub.example.org".into()]);
    let foreign = hub
        .call_with(Method::GET, "/api/info", None, Body::empty(), |r| {
            r.header(header::HOST, "evil.example")
        })
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    let proxied = hub
        .call_with(Method::GET, "/api/info", None, Body::empty(), |r| {
            r.header(header::HOST, "hub.example.org")
        })
        .await;
    assert_eq!(proxied.status, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&foreign.body).contains("`[server] allowed_hosts`"),
        "the refusal names the setting"
    );
}

#[tokio::test]
async fn the_reader_shell_tells_nothing_about_publications() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let id = pub_id(4);
    hub.publish(&lib, &id, 10).await;
    let existing = hub.get(&format!("/r/{id}"), None).await;
    let missing = hub.get(&format!("/r/{}", pub_id(9)), None).await;
    assert_eq!(existing.status, StatusCode::OK);
    assert_eq!(existing.body, missing.body);
    let csp = existing.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(
        csp.contains("script-src 'self' 'wasm-unsafe-eval'"),
        "{csp}"
    );
    assert!(csp.contains("img-src 'self' blob:"), "{csp}");
    // The reading fonts come from the hub itself.
    assert!(csp.contains("font-src 'self'"), "{csp}");
    assert!(!csp.contains("unsafe-inline"), "{csp}");
    assert_eq!(existing.headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(existing.headers[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(
        hub.get("/r/not-an-id", None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(hub.get("/pair", None).await.status, StatusCode::OK);
    for page in ["/signin", "/invite"] {
        assert_eq!(hub.get(page, None).await.status, StatusCode::OK, "{page}");
    }
    assert_eq!(hub.get("/", None).await.status, StatusCode::OK);
    let css = hub.get("/assets/hub.css", None).await;
    assert_eq!(css.status, StatusCode::OK);
    assert_eq!(css.headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
    // The waiting mark and the envelope of unread letters show with the page numbers
    // only, never beside the track.
    // Checked out with CRLF on Windows: the multi-line checks expect LF.
    let hub_css = String::from_utf8_lossy(&css.body).replace("\r\n", "\n");
    assert!(hub_css.contains(".status-line .status-marks {\n  position: absolute;"));
    // The library of a book is quieter than its title; a letter's name is gray, in the
    // accent color only while the letter is unread.
    assert!(hub_css.contains(
        ".hub-book-row a.hub-book-from {\n  padding: 0.35rem 0;\n  color: var(--muted);"
    ));
    assert!(!hub_css.contains(".mail-letter-head strong {\n  color: var(--fg);"));
    assert!(
        hub_css.contains(".mail-letter.unread .mail-letter-head strong {\n  color: var(--accent);")
    );
    assert!(
        hub_css.contains(":root.topbar-peek .status-line.has-pages:not(.returning) .status-marks,")
    );
    assert!(hub_css.contains(".status-marks > [hidden] {\n  display: none;"));
    // The envelope says that there are letters, as the Mail tab counts them; how many
    // is in its hint only. Counted again on coming back to the book.
    let mail_js = String::from_utf8(hub.get("/assets/mail.js", None).await.body).unwrap();
    assert!(mail_js.contains("mark.hidden = n === 0;"));
    assert!(mail_js.contains("mark.href = `${store.base}/mail`;"));
    // A part opened without reloading drops the way back with its x, so the status line
    // shows the track again (the way between parts, shared with the library).
    let parts_js = String::from_utf8(hub.get("/assets/parts.js", None).await.body).unwrap();
    assert!(
        parts_js
            .contains(r#"document.querySelector(".status-line").classList.remove("returning");"#)
    );
    // As a page load: the address's block is scrolled to before reader.js starts, which
    // then puts a saved place's line exactly; scrolled to after the start, the line went
    // under the top bar and the block before it was saved as the place.
    let block = parts_js.find("target.scrollIntoView();").unwrap();
    let start = parts_js.find("start({ placed: Boolean(place) });").unwrap();
    assert!(block < start, "the block is scrolled to before the start");
    assert_eq!(parts_js.matches("scrollIntoView").count(), 1);
    // hub.js has one binding named `parts` (the way between parts): a local one hid it
    // from the opening's Continue button.
    let hub_js = String::from_utf8(hub.get("/assets/hub.js", None).await.body).unwrap();
    assert!(hub_js.contains("const letters = () => mail.refreshTab()"));
    assert!(
        hub_js
            .contains(r#"addEventListener("pageshow", (event) => event.persisted && letters());"#)
    );
    let bindings = [
        "const parts ",
        "let parts ",
        "(parts)",
        "(parts,",
        ", parts)",
        " parts =>",
    ];
    let found: Vec<_> = bindings.iter().filter(|b| hub_js.contains(*b)).collect();
    assert_eq!(found, [&"let parts "], "{found:?}");
    // A record kept here that wins over a different pulled one is pushed again (the
    // hub keeps the last push; an older one pushed late replaced a newer one there).
    let store_js = String::from_utf8(hub.get("/assets/store.js", None).await.body).unwrap();
    assert!(store_js.contains("export async function localWins(p, remote, local) {"));
    assert!(store_js.contains("outbox.put({ kind: local.kind, id: local.id });"));
    // The base of a push (V3 Phase 53.6): the cursor, moved only after its page was
    // merged, or the record's own `seq`, which a change made here keeps; a refused
    // record stays in the outbox. `hub_parts_smoke.mjs` checks how it works.
    for rule in [
        "conditional(r) ? { base: Math.max(seen || 0, r.seq || 0) } : {}",
        "const seq = before && before.hub_id === record.hub_id ? before.seq : null;",
        "if (seq === null) {",
        "if ((await push(p)).refused) {",
    ] {
        assert!(store_js.contains(rule), "{rule}");
    }
    assert_eq!(
        store_js.matches("seq: null").count(),
        2,
        "a record under a new hub id and a book file's snapshot: elsewhere the base is kept"
    );
    // The reader module: WebAssembly needs its own type to compile while streaming.
    let wasm = hub.get("/assets/pkg/shelfgauge_bg.wasm", None).await;
    assert_eq!(wasm.status, StatusCode::OK);
    assert_eq!(wasm.headers[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(&wasm.body[..4], b"\0asm");
    let glue = hub.get("/assets/pkg/shelfgauge.js", None).await;
    assert_eq!(glue.status, StatusCode::OK);
    let page = String::from_utf8(existing.body).unwrap();
    assert!(page.contains("href=\"/assets/hub.css\""), "{page}");
    // The reading view: the instance's reading page, empty until the app fills it.
    assert!(page.contains(r#"<article class="reader""#), "{page}");
    assert!(
        page.contains(r#"<script type="module" src="/assets/hub.js">"#),
        "{page}"
    );
    assert!(page.contains("data-local-settings"), "{page}");
    assert!(
        !page.contains("reader.js"),
        "reader.js starts once the book is in"
    );
    // The way between parts, shared with the library's reader, before hub.js uses it.
    let parts = page
        .find(r#"<script src="/assets/parts.js"></script>"#)
        .expect("parts.js");
    assert!(parts < page.find("/assets/hub.js").unwrap(), "{page}");
    let home = String::from_utf8(hub.get("/", None).await.body).unwrap();
    assert!(home.contains(r#"id="hub-app""#), "{home}");
    assert!(!home.contains("<article"), "{home}");
    // The library's reading files are shared; nothing else of the library is.
    for (name, kind) in [
        ("style.css", "text/css; charset=utf-8"),
        ("reader.css", "text/css; charset=utf-8"),
        ("theme.js", "text/javascript; charset=utf-8"),
        ("app.js", "text/javascript; charset=utf-8"),
        ("reader.js", "text/javascript; charset=utf-8"),
        ("parts.js", "text/javascript; charset=utf-8"),
        ("icon.svg", "image/svg+xml"),
        ("hub.js", "text/javascript; charset=utf-8"),
        ("store.js", "text/javascript; charset=utf-8"),
        ("crypto.js", "text/javascript; charset=utf-8"),
    ] {
        let file = hub.get(&format!("/assets/{name}"), None).await;
        assert_eq!(file.status, StatusCode::OK, "{name}");
        assert_eq!(file.headers[header::CONTENT_TYPE], kind, "{name}");
    }
    assert_eq!(
        hub.get("/assets/hub/hub.js", None).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        !page.contains("<script>") && !page.contains("style="),
        "no inline code"
    );
    let unknown = hub.get("/nothing", None).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.error(), "not_found");
}

#[tokio::test]
async fn the_base_path_prefixes_every_route() {
    let hub = TestHub::new(|c| c.server.base_path = "/hub".into());
    assert_eq!(hub.get("/hub/api/info", None).await.status, StatusCode::OK);
    assert_eq!(
        hub.get("/api/info", None).await.status,
        StatusCode::NOT_FOUND
    );
    let page = hub.get(&format!("/hub/r/{}", pub_id(1)), None).await;
    let page = String::from_utf8(page.body).unwrap();
    assert!(page.contains("/hub/assets/hub.css"), "{page}");
    // The app finds the API and the assets under the base path.
    assert!(page.contains(r#"<body data-base="/hub">"#), "{page}");
    assert!(page.contains(r#"src="/hub/assets/hub.js""#), "{page}");
    assert_eq!(hub.get("/hub", None).await.status, StatusCode::OK);
    assert_eq!(
        hub.get("/hub/assets/reader.js", None).await.status,
        StatusCode::OK
    );
}

/// Behind a proxy that answers with its own HTML page (ngrok's free-plan warning, a
/// Wi-Fi sign-in page) the reader sends ngrok's skip header with every API call and
/// takes an HTML answer for the hub out of reach, and the worker keeps and serves only
/// ciphertext (the browser check is `.debug/TESTS/hub_smoke.mjs`, modes warn/portal).
#[tokio::test]
async fn the_reader_does_not_take_a_proxy_page_for_the_hub() {
    let hub = TestHub::open();
    let store = String::from_utf8(hub.get("/assets/store.js", None).await.body).unwrap();
    assert!(
        store.contains(r#"{ "ngrok-skip-browser-warning": "1" }"#),
        "the skip header"
    );
    assert!(
        store.contains(r#"startsWith("text/html")"#),
        "HTML is not the hub"
    );
    let sw = String::from_utf8(hub.get("/sw.js", None).await.body).unwrap();
    assert!(
        sw.contains(r#"response.headers.get("Content-Type") === "application/octet-stream""#),
        "{sw}"
    );
    assert_eq!(
        sw.matches("isBlob(").count(),
        5,
        "kept, served and checked: {sw}"
    );
    // The blobs the worker checks are served with that type.
    let lib = hub.library("smiths").await;
    let id = pub_id(4);
    hub.publish(&lib, &id, 10).await;
    let manifest = hub
        .get(&format!("/api/pub/{id}/manifest"), Some(&lib.token))
        .await;
    assert_eq!(manifest.status, StatusCode::OK);
    assert_eq!(
        manifest.headers[header::CONTENT_TYPE],
        "application/octet-stream"
    );
}

#[tokio::test]
async fn the_service_worker_and_manifest_make_the_reader_installable() {
    for (base, prefix) in [("/", ""), ("/hub", "/hub")] {
        let hub = TestHub::new(|c| c.server.base_path = base.into());
        let sw = hub.get(&format!("{prefix}/sw.js"), None).await;
        assert_eq!(sw.status, StatusCode::OK);
        assert_eq!(
            sw.headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(sw.headers[header::CACHE_CONTROL], "no-cache");
        let script = String::from_utf8(sw.body).unwrap();
        assert!(
            script.contains(&format!(r#"const BASE = "{prefix}";"#)),
            "{script}"
        );
        // Every file the shell needs offline is precached, with a version.
        for file in [
            "hub.js",
            "store.js",
            "crypto.js",
            "reader.js",
            "parts.js",
            "style.css",
            "pkg/shelfgauge_bg.wasm",
        ] {
            assert!(
                script.contains(&format!("`${{BASE}}/assets/{file}`")),
                "{file}: {script}"
            );
        }
        let version = script
            .split(r#"const VERSION = ""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap();
        assert_eq!(version.len(), 16, "{version}");
        // The same build gives the same version.
        let again =
            String::from_utf8(hub.get(&format!("{prefix}/sw.js"), None).await.body).unwrap();
        assert_eq!(script, again);

        // `cache.addAll` is all or nothing: every precached URL must answer.
        let mut urls = vec![
            format!("{prefix}/"),
            format!("{prefix}/r/00000000000000000000000000000000"),
        ];
        assert!(script.contains("const HOME = `${BASE}/`;"), "{script}");
        assert!(
            script.contains("const READER = `${BASE}/r/00000000000000000000000000000000`;"),
            "{script}"
        );
        let files = script
            .split("const FILES = [")
            .nth(1)
            .and_then(|rest| rest.split("];").next())
            .unwrap();
        for line in files.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let file = line
                .strip_prefix("`${BASE}/assets/")
                .and_then(|l| l.strip_suffix("`,"))
                .unwrap_or_else(|| panic!("{line}"));
            urls.push(format!("{prefix}/assets/{file}"));
        }
        assert!(urls.len() > 10, "{urls:?}");
        // The reading view's scripts are kept for offline reading, palette.js (the
        // Custom theme) among them.
        for file in ["palette.js", "theme.js", "reader.js"] {
            assert!(
                files.contains(&format!("/assets/{file}`")),
                "{file}: {files}"
            );
        }
        for url in &urls {
            assert_eq!(hub.get(url, None).await.status, StatusCode::OK, "{url}");
        }

        // The reading fonts are no part of the shell (installing the app would download
        // them all): the worker keeps each once drawn, under its current version.
        assert!(!files.contains("fonts/"), "{files}");
        let css = String::from_utf8(
            hub.get(&format!("{prefix}/assets/reader.css"), None)
                .await
                .body,
        )
        .unwrap();
        let fonts: Vec<&str> = css
            .split("src: url(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(fonts.len(), 24, "{fonts:?}");
        for font in fonts {
            let file = hub.get(&format!("{prefix}/assets/{font}"), None).await;
            assert_eq!(file.status, StatusCode::OK, "{font}");
            let kind = file.headers[header::CONTENT_TYPE].to_str().unwrap();
            assert!(kind.starts_with("font/"), "{font}: {kind}");
            let etag = file.headers[header::ETAG]
                .to_str()
                .unwrap()
                .trim_matches('"');
            assert!(
                script.contains(&format!("[`${{BASE}}/assets/{font}`, \"{etag}\"],")),
                "{font} in FONT_VERSIONS"
            );
        }

        let manifest = hub
            .get(&format!("{prefix}/manifest.webmanifest"), None)
            .await;
        assert_eq!(manifest.status, StatusCode::OK);
        assert_eq!(
            manifest.headers[header::CONTENT_TYPE],
            "application/manifest+json"
        );
        let json: serde_json::Value = serde_json::from_slice(&manifest.body).unwrap();
        assert_eq!(json["start_url"], format!("{prefix}/"));
        assert_eq!(json["scope"], format!("{prefix}/"));
        assert_eq!(json["display"], "standalone");
        // The navigation bar is dark under every theme: the Dark theme's background.
        let style = hub.get(&format!("{prefix}/assets/style.css"), None).await;
        let style = String::from_utf8(style.body).unwrap();
        let dark = style
            .split(":root[data-theme=\"dark\"] {")
            .nth(1)
            .and_then(|rule| rule.split("--bg: ").nth(1))
            .and_then(|rest| rest.split(';').next());
        assert_eq!(json["theme_color"].as_str(), dark, "{json}");
        // Chrome refuses to install without 192 and 512 pixel raster icons.
        for size in ["192x192", "512x512"] {
            let icon = json["icons"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["sizes"] == size && i["type"] == "image/png")
                .unwrap_or_else(|| panic!("no {size} PNG icon: {json}"));
            let src = icon["src"].as_str().unwrap();
            assert!(src.starts_with(&format!("{prefix}/assets/")), "{src}");
            let png = hub.get(src, None).await;
            assert_eq!(png.status, StatusCode::OK, "{src}");
            assert_eq!(png.headers[header::CONTENT_TYPE], "image/png");
            let side: u32 = size.split_once('x').unwrap().0.parse().unwrap();
            // The PNG header's width and height.
            assert_eq!(&png.body[..8], b"\x89PNG\r\n\x1a\n");
            assert_eq!(png.body[16..20], side.to_be_bytes());
            assert_eq!(png.body[20..24], side.to_be_bytes());
        }
        let page = String::from_utf8(hub.get(&format!("{prefix}/"), None).await.body).unwrap();
        assert!(
            page.contains(&format!(
                r#"<link rel="manifest" href="{prefix}/manifest.webmanifest">"#
            )),
            "{page}"
        );
        // The status bar's color: theme.js finds the tag above it and fills it in.
        for path in [
            "/".to_owned(),
            format!("/r/{}", "0".repeat(32)),
            "/mail".into(),
        ] {
            let html = hub.get(&format!("{prefix}{path}"), None).await.body;
            let html = String::from_utf8(html).unwrap();
            let meta = html.find(r#"<meta name="theme-color""#);
            let style = html.find("/assets/style.css");
            let theme = html.find("/assets/theme.js");
            assert!(meta.is_some() && meta < theme && style < theme, "{html}");
        }
        let theme = hub.get(&format!("{prefix}/assets/theme.js"), None).await;
        let theme = String::from_utf8(theme.body).unwrap();
        assert!(theme.contains("applyCustom();\n    paintStatusBar();"));
        assert!(theme.contains(r#"meta[name="theme-color"]"#));
        // The avatar's menu is on every page, also without hub.js a way to My account
        // (V3 Phase 53.3). The reading view's home link, the outline logo (a phone only), leads to the Bookshelf.
        assert!(page.contains(r#"class="icon-button home-link""#), "{page}");
        let read = hub
            .get(&format!("{prefix}/r/{}", "0".repeat(32)), None)
            .await;
        assert_eq!(read.status, StatusCode::OK);
        let read = String::from_utf8(read.body).unwrap();
        assert!(read.contains(r#"class="toc-book""#), "{read}");
        // The sidebar's book link: the Bookshelf until hub.js finds the book's card.
        assert!(
            read.contains(&format!(
                r#"<a class="toc-book-link" href="{prefix}/" title="Bookshelf">"#
            )),
            "{read}"
        );
        assert!(
            read.contains(&format!(
                r##"<a class="icon-button home-link" href="{prefix}/" title="Bookshelf" aria-label="Bookshelf">
    <svg class="icon brand-logo" aria-hidden="true"><use href="#i-logo"></use></svg>"##
            )),
            "{read}"
        );
        let mail = String::from_utf8(hub.get(&format!("{prefix}/mail"), None).await.body).unwrap();
        // No avatar while reading.
        assert!(!read.contains("account-link") && !read.contains("account-menu"));
        for html in [&page, &mail] {
            assert!(
                html.contains(&format!(
                    r#"<a class="avatar-button account-link" href="{prefix}/device""#
                )) && html.contains(r#"<details class="profile-menu account-menu" hidden>"#),
                "{html}"
            );
        }
    }
}

/// The states of a request for a catalog follow each other within a second: each
/// version kept is newer than the one before, or the sync may bring the older back.
#[test]
fn a_request_kept_again_is_newer() {
    let access = include_str!("../assets/hub/access.js");
    assert!(
        access.contains("value.updated_at = Math.max(nowS(), Number(value.updated_at || 0) + 1);")
    );
}

/// Signing in opens the Bookshelf at once: the first sync goes on there, where it is
/// seen, not behind the form's "Working…". Notes started anew pull first: the number of
/// their key comes after every one the records name.
#[test]
fn signing_in_does_not_wait_for_a_sync() {
    let body = |js: &str, name: &str| {
        js.replace("\r\n", "\n")
            .split_once(name)
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .expect(name)
            .0
            .to_owned()
    };
    let hub = include_str!("../assets/hub/hub.js");
    assert!(!body(hub, "async function signinPage(").contains("syncAccount"));
    let account = include_str!("../assets/hub/account.js");
    let anew = body(account, "async function startAnew(");
    let pull = anew.find("await store.pull(p);").expect("a pull");
    assert!(pull < anew.find("store.olderData(p)").expect("the records"));
}

/// A takedown told while the book is still being opened is not lost: the page hears it
/// from its start and looks before it shows the book, or says why it did not open.
#[test]
fn a_takedown_during_the_opening_closes_the_book() {
    let hub = include_str!("../assets/hub/hub.js").replace("\r\n", "\n");
    // At the module's level, not once a book is open.
    assert!(hub.contains("\nnavigator.serviceWorker?.addEventListener(\"message\", (event) => {\n  if (event.data && event.data.type === \"taken-down\")"));
    assert!(hub.contains("\nstore.takedowns.addEventListener(\"taken-down\""));
    let opening = hub.split_once("async function readerPage(").unwrap().1;
    let looks: Vec<_> = opening.match_indices("if (takenDown.has(id)) {").collect();
    let shown = opening
        .find("view = { book, item, p, index: -1 };")
        .unwrap();
    let failed = opening
        .find("readerMessage(\"The book could not be opened\"")
        .unwrap();
    assert_eq!(looks.len(), 2);
    assert!(looks[0].0 < shown && shown < looks[1].0 && looks[1].0 < failed);
}

/// Several accounts in one browser, one of them active (V3 Phase 53.3): nothing of the
/// others is mixed in, nothing of theirs is lost, and the hub is not told more than
/// needed. The behaviour itself is checked in a browser (`accounts_smoke.mjs`).
#[test]
fn one_account_is_active_in_a_browser() {
    let hub = include_str!("../assets/hub/hub.js").replace("\r\n", "\n");
    let store = include_str!("../assets/hub/store.js").replace("\r\n", "\n");
    let bookfile = include_str!("../assets/hub/bookfile.js");
    let showcase = include_str!("../assets/hub/showcase.js");
    let access = include_str!("../assets/hub/access.js");
    // No page mixes accounts or takes one from its address.
    for gone in ["All shelves", "?all=1", "showLibrary", "hub-library-switch"] {
        assert!(!hub.contains(gone), "{gone} is still in hub.js");
    }
    for js in [showcase, access] {
        assert!(!js.contains("lib:") && !js.contains(r#"get("lib")"#));
    }
    // A page keeps the account it was opened with, whatever another tab switches to.
    assert!(store.contains("(pageAccount && await account(pageAccount)) || await active()"));
    assert!(store.contains(r#"new BroadcastChannel("shelfgauge-account")"#));
    // A hidden page reads nothing when told of a switch: frozen by the phone, it would
    // hold up the database for every other page.
    assert!(store.contains("missed = document.visibilityState === \"hidden\";"));
    assert!(store.contains("changes.addEventListener(\"message\", told);"));
    // Nor does a page left by a switch take the new one (Back shows it again), and an
    // address shown as another account loses that account's place.
    assert!(store.contains("replacedHere = id !== pageAccount;"));
    assert!(hub.contains("{ sgAccount: v.p.account }"));
    assert!(hub.contains("await dropOthersPlace();\n    let found = await findAccount(id);"));
    // Forgetting one account keeps the downloads another one has, and the last used of
    // the others becomes active.
    assert!(store.contains("(await publicationsOf(a)).forEach((id) => publications.delete(id));"));
    assert!(store.contains("const next = lastUsed("));
    // A book or a book file of another account opens only after a switch asked for; the
    // hub is asked as the active account alone.
    let find = hub
        .split_once("async function findAccount(id) {")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .expect("findAccount in hub.js")
        .0;
    assert!(find.contains("return { elsewhere: other };"), "{find}");
    assert!(!find.contains("store.blob(other"), "{find}");
    assert!(bookfile.contains("throw new OtherAccount(others[0]);"));
    assert!(!bookfile.contains("setCurrent"));
    // The accounts not active are only sent for, and only when something waits.
    let send = hub
        .split_once("async function sendOthers(p) {")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .expect("sendOthers in hub.js")
        .0;
    assert!(send.contains("await store.waiting(a)") && send.contains("await store.push(a)"));
    assert!(!send.contains("pull") && !send.contains("syncAccount"));
    // The avatar leads to My account; only there it opens the menu.
    assert!(hub.contains(r#"if (route !== "/device") {"#));
    assert!(hub.contains("Sign out of all accounts"));
    // Sign out of all accounts loses no marks without naming them and asking.
    assert!(hub.contains("Sign out anyway and lose it?"));
}

#[tokio::test]
async fn book_files_open_through_the_installed_app() {
    for (base, prefix) in [("/", ""), ("/hub", "/hub")] {
        let hub = TestHub::new(|c| c.server.base_path = base.into());
        let manifest = hub
            .get(&format!("{prefix}/manifest.webmanifest"), None)
            .await;
        let json: serde_json::Value = serde_json::from_slice(&manifest.body).unwrap();
        let handler = &json["file_handlers"][0];
        assert_eq!(handler["action"], format!("{prefix}/open"));
        assert_eq!(
            handler["accept"]["application/vnd.shelfgauge.book"],
            json!([".sgbook", ".sgb"])
        );
        let share = &json["share_target"];
        assert_eq!(share["action"], format!("{prefix}/share"));
        assert_eq!(share["method"], "POST");
        assert_eq!(share["enctype"], "multipart/form-data");
        assert_eq!(
            share["params"]["files"][0]["accept"],
            json!(["application/vnd.shelfgauge.book", ".sgbook", ".sgb"])
        );

        // The Showcase page is the shell too (Phase 31).
        let showcase = hub.get(&format!("{prefix}/showcase"), None).await;
        assert_eq!(showcase.status, StatusCode::OK);
        assert!(
            String::from_utf8(showcase.body)
                .unwrap()
                .contains(r#"id="hub-app""#)
        );

        // `/open` is the shell (the app takes the file), served offline as the shelf.
        let open = hub.get(&format!("{prefix}/open"), None).await;
        assert_eq!(open.status, StatusCode::OK);
        let page = String::from_utf8(open.body).unwrap();
        assert!(page.contains(r#"id="hub-app""#), "{page}");
        let sw = String::from_utf8(hub.get(&format!("{prefix}/sw.js"), None).await.body).unwrap();
        assert!(
            sw.contains("pair|open|device|signin|invite|recover|showcase|to|mail|r"),
            "{sw}"
        );
        assert!(sw.contains("`${BASE}/share`"), "{sw}");

        // A share no Service Worker took: the body is not read, the shelf says so.
        let shared = hub
            .call_with(
                Method::POST,
                &format!("{prefix}/share"),
                None,
                Body::from(vec![0u8; 4 << 20]),
                |r| r.header(header::CONTENT_TYPE, "multipart/form-data; boundary=x"),
            )
            .await;
        assert_eq!(shared.status, StatusCode::SEE_OTHER);
        assert_eq!(
            shared.headers[header::LOCATION],
            format!("{prefix}/?shared=lost")
        );
    }
}

#[test]
fn a_hub_is_created_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("hub");
    let err = Hub::open(&data, false).unwrap_err();
    assert!(matches!(err, HubError::NotAHub(_)), "{err}");
    assert!(!data.exists());
    let opened = Hub::open(&data, true).unwrap();
    assert!(opened.created);
    assert!(data.join("hub.toml").is_file());
    assert!(data.join("hub.sqlite").is_file());
    drop(opened);
    let reopened = Hub::open(&data, false).unwrap();
    assert!(!reopened.created);
    // The file's values are the defaults; `auto` was found on this machine.
    let mut config = (*reopened.hub.config()).clone();
    assert!(config.machine.is_some());
    config.machine = None;
    assert_eq!(config, HubConfig::default());
}

#[tokio::test]
async fn a_signed_in_device_names_itself_only() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let phone = issued(&hub.login("olga.smiths", 1).await);
    let name = |id: i64, token: String| {
        let hub = &hub;
        async move {
            hub.send(
                Method::PUT,
                &format!("/api/devices/{id}/name"),
                Some(&token),
                json!({ "name": b64(b"sealed phone name") }),
            )
            .await
        }
    };
    assert_eq!(
        name(phone.id, phone.token.clone()).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        name(olga.id, phone.token.clone()).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        name(phone.id, lib.token.clone()).await.status,
        StatusCode::FORBIDDEN
    );
    let devices = hub.get("/api/devices", Some(&olga.token)).await.json();
    assert_eq!(devices["devices"][1]["name"], b64(b"sealed phone name"));
    assert_eq!(devices["devices"][0]["name"], serde_json::Value::Null);
}

/// A well-formed sealed catalog blob (catalog format version 3, no header) of `len`
/// bytes after the framing.
fn catalog_blob(len: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![0, 3, 0, 0];
    data.extend_from_slice(&[7; 12]);
    data.extend(std::iter::repeat_n(fill, len.max(16)));
    data
}

#[tokio::test]
async fn the_catalog_is_written_by_the_library_and_read_by_its_members() {
    let hub = TestHub::open();
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["catalog_formats"], json!({ "min": 3, "max": 3 }));
    assert_eq!(info["limits"]["max_catalog_blob_bytes"], 4 * 1024 * 1024);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let other = hub.library("joneses").await;
    let stranger = hub.member(&other, "ann", 2).await;
    let cover = format!("t/{}", "ab".repeat(16));
    for path in ["index", "c/0", "c/1", cover.as_str()] {
        let put = hub
            .put(
                &format!("/api/catalog/{path}"),
                &lib.token,
                catalog_blob(100, 1),
            )
            .await;
        assert_eq!(put.status, StatusCode::CREATED, "{path}");
    }
    let again = hub
        .put("/api/catalog/c/1", &lib.token, catalog_blob(50, 2))
        .await;
    assert_eq!(again.status, StatusCode::NO_CONTENT);

    // A member's device reads, never writes or deletes; another library sees nothing.
    let read = hub.get("/api/catalog/c/1", Some(&olga.token)).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body, catalog_blob(50, 2));
    assert_eq!(read.headers[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(
        hub.get("/api/catalog/index", Some(&lib.token)).await.status,
        StatusCode::OK
    );
    for token in [&stranger.token, &other.token] {
        assert_eq!(
            hub.get("/api/catalog/index", Some(token)).await.status,
            StatusCode::NOT_FOUND
        );
    }
    let refused = hub
        .put("/api/catalog/c/0", &olga.token, catalog_blob(10, 3))
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        hub.delete("/api/catalog/c/0", &olga.token).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        hub.get("/api/catalog", Some(&olga.token)).await.status,
        StatusCode::FORBIDDEN,
        "the listing is the library's"
    );

    // The library's listing, and deleting a thumbnail.
    let list = hub.get("/api/catalog", Some(&lib.token)).await.json();
    let paths: Vec<&str> = list["blobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["c/0", "c/1", "index", cover.as_str()]);
    assert_eq!(list["blobs"][1]["size"], catalog_blob(50, 2).len());
    assert_eq!(
        hub.delete(&format!("/api/catalog/{cover}"), &lib.token)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.delete(&format!("/api/catalog/{cover}"), &lib.token)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        hub.get(&format!("/api/catalog/{cover}"), Some(&olga.token))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn catalog_uploads_are_checked() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    // Unknown paths are not found, before anything is read.
    for path in ["manifest", "c/01", "c/x", "t/AB", "index/x", "p/0"] {
        let put = hub
            .put(
                &format!("/api/catalog/{path}"),
                &lib.token,
                catalog_blob(10, 0),
            )
            .await;
        assert_eq!(put.status, StatusCode::NOT_FOUND, "{path}");
    }
    // A publication blob (version 2), an older version (1), an unknown one and
    // garbage are refused.
    for body in [
        blob(10, 0),
        [&[0u8, 1][..], &catalog_blob(10, 0)[2..]].concat(),
        [&[0u8, 9][..], &catalog_blob(10, 0)[2..]].concat(),
        vec![1, 2, 3],
    ] {
        let put = hub.put("/api/catalog/index", &lib.token, body).await;
        assert_eq!(put.status, StatusCode::BAD_REQUEST);
    }
    // Larger than a catalog blob may be.
    let big = hub
        .put(
            "/api/catalog/c/0",
            &lib.token,
            catalog_blob(4 * 1024 * 1024, 0),
        )
        .await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        hub.get("/api/catalog", Some(&lib.token)).await.json()["blobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn catalog_bytes_count_against_the_library_and_the_hub() {
    let hub = TestHub::new(|c| c.quotas.max_bytes = 1000);
    let lib = hub.library("smiths").await;
    let before = hub.state.hub().total_bytes().unwrap();
    let put = |path: &'static str, len: usize| {
        let token = lib.token.clone();
        let hub = &hub;
        async move {
            hub.put(
                &format!("/api/catalog/{path}"),
                &token,
                catalog_blob(len, 0),
            )
            .await
        }
    };
    assert_eq!(put("c/0", 600).await.status, StatusCode::CREATED);
    assert_eq!(
        hub.state.hub().total_bytes().unwrap(),
        before + catalog_blob(600, 0).len() as u64
    );
    let over = put("c/1", 600).await;
    assert_eq!(over.error(), "quota_exceeded");
    // Replacing counts only the new size; publications share the quota.
    assert_eq!(put("c/0", 100).await.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.publish(&lib, &pub_id(1), 900).await.error(),
        "quota_exceeded"
    );
    assert_eq!(
        hub.publish(&lib, &pub_id(1), 700).await.status,
        StatusCode::CREATED
    );
    hub.delete("/api/catalog/c/0", &lib.token).await;
    hub.delete(&format!("/api/pub/{}", pub_id(1)), &lib.token)
        .await;
    assert_eq!(hub.state.hub().total_bytes().unwrap(), before);
}

#[tokio::test]
async fn catalog_blobs_never_expire_and_go_with_their_library() {
    let hub = TestHub::new(|c| {
        c.limits.publication_expiry_days = 10;
        c.libraries.expiry_days = 30;
    });
    let lib = hub.library("smiths").await;
    let before = hub.state.hub().total_bytes().unwrap();
    hub.put("/api/catalog/index", &lib.token, catalog_blob(100, 0))
        .await;
    hub.publish(&lib, &pub_id(1), 10).await;
    hub.advance(20 * 86_400);
    hub.get("/api/account", Some(&lib.token)).await;
    assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 1);
    assert_eq!(
        hub.get("/api/catalog/index", Some(&lib.token)).await.status,
        StatusCode::OK,
        "a catalog is not a publication"
    );
    assert_eq!(
        hub.delete("/api/library", &lib.token).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(hub.state.hub().total_bytes().unwrap(), before);
    // And with an idle library.
    let idle = hub.library("idle").await;
    hub.put("/api/catalog/index", &idle.token, catalog_blob(100, 0))
        .await;
    hub.advance(31 * 86_400);
    hub.state.hub().expire(hub.now()).unwrap();
    assert_eq!(hub.state.hub().total_bytes().unwrap(), before);
}

#[tokio::test]
async fn pending_requests_report_only_request_records() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let ivan = hub.member(&lib, "ivan", 2).await;
    let pending = || async {
        hub.get("/api/library/pending", Some(&lib.token))
            .await
            .json()
    };
    assert_eq!(pending().await["accounts"], json!([]));
    assert_eq!(
        hub.get("/api/library/pending", Some(&olga.token))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let push = |token: String, kind: &'static str, id: &'static str| {
        let hub = &hub;
        async move {
            let answer = hub
                .post(
                    "/api/sync",
                    Some(&token),
                    json!({ "records": [{ "kind": kind, "id": id, "data": b64(&[1; 40]) }] }),
                )
                .await;
            assert_eq!(answer.status, StatusCode::OK, "{kind}");
            answer.json()["seq"].as_i64().unwrap()
        }
    };
    // Reading positions are not requests.
    push(olga.token.clone(), "p", "p").await;
    assert_eq!(pending().await["accounts"], json!([]));
    let asked = push(olga.token.clone(), "book_request", "r1").await;
    let covers = push(ivan.token.clone(), "cover_request", "covers").await;
    assert_eq!(
        pending().await["accounts"],
        json!([
            { "id": olga.account, "seq": asked },
            { "id": ivan.account, "seq": covers },
        ])
    );
    // Other changes of the account do not move it; the library's answer does.
    push(olga.token.clone(), "p", "a").await;
    assert_eq!(pending().await["accounts"][0]["seq"], asked);
    let answered = hub
        .sync_as(
            &lib,
            &olga.account,
            Some(json!({ "records": [{ "kind": "book_request", "id": "r1", "data": null }] })),
        )
        .await;
    assert_eq!(answered.status, StatusCode::OK);
    let answer_seq = answered.json()["seq"].as_i64().unwrap();
    assert_eq!(pending().await["accounts"][0]["seq"], answer_seq);
    assert!(answer_seq > asked);
}

#[tokio::test]
async fn members_see_when_their_librarys_computer_last_checked_in() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let other = hub.library("joneses").await;
    let ann = hub.member(&other, "ann", 2).await;
    let online_at = |token: String| {
        let hub = &hub;
        async move { hub.get("/api/account", Some(&token)).await.json()["library_online_at"].clone() }
    };
    assert_eq!(
        online_at(olga.token.clone()).await,
        Value::Null,
        "not known yet"
    );
    hub.advance(75);
    let check = hub
        .get("/api/library/pending?online=1", Some(&lib.token))
        .await;
    assert_eq!(check.status, StatusCode::OK);
    let now = hub.now();
    assert_eq!(
        online_at(olga.token.clone()).await,
        json!(now - now % 60),
        "to the minute"
    );
    assert_eq!(
        online_at(ann.token.clone()).await,
        Value::Null,
        "another library's"
    );
    // A library that does not let its members know: forgotten.
    hub.get("/api/library/pending", Some(&lib.token)).await;
    assert_eq!(online_at(olga.token.clone()).await, Value::Null);
    // Only the library's token checks in.
    assert_eq!(
        hub.get("/api/library/pending?online=1", Some(&olga.token))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(online_at(olga.token.clone()).await, Value::Null);
}

/// Runs `call` and how long it took.
async fn timed<T>(call: impl Future<Output = T>) -> (T, std::time::Duration) {
    let started = std::time::Instant::now();
    let answer = call.await;
    (answer, started.elapsed())
}

/// Waits `ms` milliseconds of real time.
async fn pause(ms: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

/// A record pushed by `token`; its sequence number.
async fn push_one(hub: &TestHub, token: &str, kind: &str, id: &str) -> i64 {
    let answer = hub
        .post(
            "/api/sync",
            Some(token),
            json!({ "records": [{ "kind": kind, "id": id, "data": b64(&[1; 40]) }] }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{kind}");
    answer.json()["seq"].as_i64().unwrap()
}

const SECOND: std::time::Duration = std::time::Duration::from_secs(1);

/// The bound of an answer "at once", well under the holds of 5 s and more the tests
/// use (CI machines can be slow).
const AT_ONCE: std::time::Duration = std::time::Duration::from_secs(3);

#[tokio::test]
async fn info_names_the_longest_hold() {
    let hub = TestHub::open();
    assert_eq!(hub.get("/api/info", None).await.json()["wait_max"], 25);
}

/// V3 Phase 56.2: the pending answer carries a mark of what the operator did to the
/// library; another one only after such an act, never after the library's own traffic,
/// and it is no part of `mark` (the watcher's reason to wake).
#[tokio::test]
async fn the_pending_check_marks_what_the_operator_did() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let other = hub.library("others").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let pending = |token: String| {
        let hub = &hub;
        async move {
            let json = hub.get("/api/library/pending", Some(&token)).await.json();
            let text = |key: &str| json[key].as_str().unwrap().to_owned();
            (text("state"), text("mark"))
        }
    };
    let (first, _) = pending(lib.token.clone()).await;
    let (other_first, _) = pending(other.token.clone()).await;
    push_one(&hub, &olga.token, "book_request", "r1").await;
    let (state, mark) = pending(lib.token.clone()).await;
    assert_eq!(state, first, "a request is no act of the operator");

    let h = hub.state.hub();
    // The summaries name no library; `smiths` was created first.
    let id = (h.libraries().unwrap().iter()).map(|l| l.id).min().unwrap();
    let mut seen = vec![first];
    for (suspend, reason) in [(true, "a complaint"), (false, "cleared")] {
        h.set_library_suspended(id, suspend, reason, hub.now())
            .unwrap();
        let (state, same) = pending(lib.token.clone()).await;
        assert_eq!(same, mark);
        assert!(!seen.contains(&state), "{state} in {seen:?}");
        seen.push(state);
    }
    h.set_account_suspended(
        &h.account("olga", "smiths").unwrap().unwrap(),
        true,
        "spam",
        hub.now(),
    )
    .unwrap();
    let (state, _) = pending(lib.token.clone()).await;
    assert!(!seen.contains(&state), "a notice: {state} in {seen:?}");
    assert_eq!(pending(other.token.clone()).await.0, other_first);
}

#[tokio::test]
async fn a_held_pending_check_answers_when_a_member_asks_and_not_before() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let first = hub
        .get("/api/library/pending", Some(&lib.token))
        .await
        .json();
    assert_eq!(first["accounts"], json!([]));
    let mark = first["mark"].as_str().unwrap().to_owned();
    let uri = format!("/api/library/pending?wait=5&seen={mark}");
    let held = hub.get(&uri, Some(&lib.token));
    let pushes = async {
        pause(300).await;
        // Not a request: the call stays held.
        push_one(&hub, &olga.token, "p", "p").await;
        pause(500).await;
        push_one(&hub, &olga.token, "book_request", "r1").await
    };
    let ((answer, took), asked) = tokio::join!(timed(held), pushes);
    assert_eq!(answer.status, StatusCode::OK);
    assert!(took >= std::time::Duration::from_millis(700), "{took:?}");
    assert!(took < 3 * SECOND, "{took:?}");
    let json = answer.json();
    assert_eq!(
        json["accounts"],
        json!([{ "id": olga.account, "seq": asked }])
    );
    assert_ne!(json["mark"], mark.as_str());
}

#[tokio::test]
async fn a_held_pending_check_answers_at_once_when_something_moved_and_else_times_out() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let stale = hub
        .get("/api/library/pending", Some(&lib.token))
        .await
        .json()["mark"]
        .as_str()
        .unwrap()
        .to_owned();
    push_one(&hub, &olga.token, "cover_request", "covers").await;
    // Moved since the mark the library saw: at once.
    let (answer, took) = timed(hub.get(
        &format!("/api/library/pending?wait=5&seen={stale}"),
        Some(&lib.token),
    ))
    .await;
    assert!(took < AT_ONCE, "{took:?}");
    let mark = answer.json()["mark"].as_str().unwrap().to_owned();
    assert_ne!(mark, stale);
    // Nothing new: held to the end, the same mark.
    let (answer, took) = timed(hub.get(
        &format!("/api/library/pending?wait=1&seen={mark}"),
        Some(&lib.token),
    ))
    .await;
    assert!(took >= SECOND, "{took:?}");
    assert_eq!(answer.json()["mark"], mark.as_str());
    // The library's own answer moves the mark too, but does not wake a held check.
    let uri = format!("/api/library/pending?wait=1&seen={mark}");
    let held = hub.get(&uri, Some(&lib.token));
    let answer_it = async {
        pause(200).await;
        let answered = hub
            .sync_as(
                &lib,
                &olga.account,
                Some(json!({ "records": [{ "kind": "cover_request", "id": "covers", "data": null }] })),
            )
            .await;
        assert_eq!(answered.status, StatusCode::OK);
    };
    let ((_, took), ()) = tokio::join!(timed(held), answer_it);
    assert!(took >= SECOND, "{took:?}");
    // Without `seen` (an older library, the first check): at once.
    let (_, took) = timed(hub.get("/api/library/pending?wait=5", Some(&lib.token))).await;
    assert!(took < AT_ONCE, "{took:?}");
    // A `wait` that is not a number is refused.
    assert_eq!(
        hub.get("/api/library/pending?wait=soon", Some(&lib.token))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn the_library_stays_online_while_its_check_is_held() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let mark = hub
        .get("/api/library/pending", Some(&lib.token))
        .await
        .json()["mark"]
        .as_str()
        .unwrap()
        .to_owned();
    let uri = format!("/api/library/pending?online=1&wait=2&seen={mark}");
    let held = hub.get(&uri, Some(&lib.token));
    let look = async {
        pause(300).await;
        hub.get("/api/account", Some(&olga.token)).await.json()["library_online_at"].clone()
    };
    let (_, during) = tokio::join!(held, look);
    let now = hub.now();
    assert_eq!(during, json!(now - now % 60));
}

#[tokio::test]
async fn a_held_sync_answers_on_any_push_to_the_account() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let since = push_one(&hub, &olga.token, "book_request", "r1").await;
    // Something after `since` already: at once.
    let (answer, took) = timed(hub.get(
        &format!("/api/sync?since={}&wait=5", since - 1),
        Some(&olga.token),
    ))
    .await;
    assert!(took < AT_ONCE, "{took:?}");
    assert_eq!(answer.json()["seq"], since);
    // The library's answer wakes the member's held call.
    let uri = format!("/api/sync?since={since}&wait=5");
    let held = hub.get(&uri, Some(&olga.token));
    let answer_it = async {
        pause(300).await;
        hub.sync_as(
            &lib,
            &olga.account,
            Some(json!({ "records": [{ "kind": "book_request", "id": "r1", "data": null }] })),
        )
        .await
        .json()["seq"]
            .as_i64()
            .unwrap()
    };
    let ((answer, took), answered) = tokio::join!(timed(held), answer_it);
    assert!(
        took < AT_ONCE + std::time::Duration::from_millis(300),
        "{took:?}"
    );
    let json = answer.json();
    assert_eq!(json["seq"], answered);
    assert_eq!(json["records"][0]["id"], "r1");
    assert_eq!(json["records"][0]["data"], Value::Null);
    // Another account's push does not.
    let ivan = hub.member(&lib, "ivan", 2).await;
    let uri = format!("/api/sync?since={answered}&wait=1");
    let held = hub.get(&uri, Some(&olga.token));
    let other = async {
        pause(200).await;
        push_one(&hub, &ivan.token, "p", "p").await;
    };
    let ((answer, took), ()) = tokio::join!(timed(held), other);
    assert!(took >= SECOND, "{took:?}");
    assert_eq!(answer.json()["records"], json!([]));
}

/// Phase A, decision 10: a held call's re-poll with nothing new waits without
/// reading the database first (the sequence number and the pending mark last read
/// are remembered); a push makes the next call read and answer the change; a change
/// that signals nothing (another process) is seen when the call ends.
#[tokio::test]
async fn a_repoll_with_nothing_new_reads_the_database_once() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let since = push_one(&hub, &olga.token, "p", "p").await;
    let reads = async |uri: &str, token: &str| {
        let before = hub.state.reads();
        let (answer, took) = timed(hub.get(uri, Some(token))).await;
        (answer.json(), took, hub.state.reads() - before)
    };
    let uri = format!("/api/sync?since={since}&wait=1");
    // The push forgot the number: the first call reads it, the next does not.
    let (_, took, first) = reads(&uri, &olga.token).await;
    assert!(took >= SECOND, "{took:?}");
    let (answer, took, again) = reads(&uri, &olga.token).await;
    assert!(took >= SECOND, "{took:?}");
    assert_eq!(again, first - 1, "{first} then {again}");
    assert_eq!(answer["seq"], since);
    // A push: the next call reads and answers at once.
    let pushed = push_one(&hub, &olga.token, "p", "q").await;
    let (answer, took, _) = reads(&format!("/api/sync?since={since}&wait=5"), &olga.token).await;
    assert!(took < AT_ONCE, "{took:?}");
    assert_eq!(answer["seq"], pushed);
    // Another process moves the account without a signal: the held call still answers
    // it, at its end.
    let uri = format!("/api/sync?since={pushed}&wait=1");
    reads(&uri, &olga.token).await;
    let other = rusqlite::Connection::open(hub.dir.path().join("hub.sqlite")).unwrap();
    let moved = other
        .execute("UPDATE accounts SET seq = seq + 1 WHERE seq = ?1", [pushed])
        .unwrap();
    assert_eq!(moved, 1);
    let (answer, took, _) = reads(&uri, &olga.token).await;
    assert!(took >= SECOND, "{took:?}");
    assert_eq!(answer["seq"], pushed + 1);
    // The library's check: the mark it read is remembered too.
    let mark = hub
        .get("/api/library/pending", Some(&lib.token))
        .await
        .json()["mark"]
        .as_str()
        .unwrap()
        .to_owned();
    let uri = format!("/api/library/pending?wait=1&seen={mark}");
    let (answer, took, held) = reads(&uri, &lib.token).await;
    assert!(took >= SECOND, "{took:?}");
    assert_eq!(answer["mark"], mark.as_str());
    let (_, _, fresh) = reads("/api/library/pending", &lib.token).await;
    assert_eq!(held, fresh, "a held check reads as much as one at once");
    // A request: read again, at once.
    push_one(&hub, &olga.token, "book_request", "r1").await;
    let (answer, took, _) = reads(&uri, &lib.token).await;
    assert!(took < AT_ONCE, "{took:?}");
    assert_ne!(answer["mark"], mark.as_str());
}

/// Phase A, decision 10: the hub also speaks HTTP/2 with prior knowledge (h2c, as
/// Caddy's `transport http { versions h2c 2 }` does) on its one port: `/api/info`, a
/// held pull and a push over one connection, the host taken from the authority.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_speaks_http2_with_prior_knowledge() {
    use http_body_util::{BodyExt as _, Full};
    // The host only in the authority, as HTTP/2 carries it.
    let hub = TestHub::new(|c| c.server.allowed_hosts = vec!["hub.example.org".into()]);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let since = push_one(&hub, &olga.token, "p", "p").await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(shelfgauge::hub::serve(
        listener,
        hub.state.clone(),
        async move {
            let _ = stopped.await;
        },
    ));
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .unwrap();
    tokio::spawn(connection);
    let send = |method: &str, path: &str, body: Option<Value>| {
        let mut sender = sender.clone();
        let request = axum::http::Request::builder()
            .method(method)
            .uri(format!("http://hub.example.org{path}"))
            .header("authorization", format!("Bearer {}", olga.token))
            .header("content-type", "application/json")
            .body(Full::new(axum::body::Bytes::from(
                body.map(|b| b.to_string()).unwrap_or_default(),
            )))
            .unwrap();
        async move {
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.version(), axum::http::Version::HTTP_2);
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (
                status,
                serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
            )
        }
    };
    let (status, info) = send("GET", "/api/info", None).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["wait_max"], 25);
    // A held pull and the push that wakes it, as two streams of one connection.
    let held = send("GET", &format!("/api/sync?since={since}&wait=5"), None);
    let push = async {
        pause(300).await;
        send(
            "POST",
            "/api/sync",
            Some(json!({ "records": [{ "kind": "p", "id": "q", "data": b64(&[1; 40]) }] })),
        )
        .await
    };
    let (((status, pulled), took), (pushed, answer)) = tokio::join!(timed(held), push);
    assert_eq!((status, pushed), (StatusCode::OK, StatusCode::OK));
    assert!(took < AT_ONCE, "{took:?}");
    assert_eq!(pulled["seq"], answer["seq"]);
    // An address of this hub is known by the authority (no `Host` header in HTTP/2).
    let (status, found) = send(
        "POST",
        "/api/lookup",
        Some(json!({ "address": "smiths@hub.example.org" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["library"], lib.id.as_str());
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

/// Phase A, decision 12: the reader pushes the reading position only when reading
/// stops: no timed push after a save; a save as the page is hidden or left pushes at
/// once with `keepalive`, leaving without a new place pushes what waits; marks still
/// go a second after.
#[tokio::test]
async fn the_reader_pushes_the_position_when_reading_stops() {
    let hub = TestHub::open();
    let text = async |name: &str| {
        String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
            .unwrap()
            .replace("\r\n", "\n")
    };
    let hub_js = text("hub.js").await;
    let start = hub_js
        .find("async savePosition(body, keepalive) {")
        .expect("savePosition");
    let end = start + hub_js[start..].find("async find(raw) {").expect("after it");
    let save = &hub_js[start..end];
    assert!(
        !save.contains("sync.later("),
        "no timed push of the position"
    );
    assert!(save.contains("if (keepalive) {"));
    assert!(save.contains("sync.push({ keepalive: true });"));
    assert!(save.contains("leaving() {\n      sync.push({ keepalive: true });\n    },"));
    assert!(!hub_js.contains("sync.later(10000)"));
    assert!(
        hub_js.matches("sync.later(1000);").count() >= 3,
        "marks still go soon"
    );
    // The hidden page pushes what waits; the 5-minute round too.
    assert!(hub_js.contains("this.push({ keepalive: true });"));
    assert!(hub_js.contains("}, 5 * 60 * 1000);"));
    let reader = text("reader.js").await;
    for part in [
        "const saving = settlePlace(leaving);",
        "if (leaving && !saving && source.leaving) {",
        "window.addEventListener(\"pagehide\", () => {\n      going = true;\n      leave();",
        "onAbort(leave);",
    ] {
        assert!(reader.contains(part), "{part} missing in reader.js");
    }
}

/// A hidden page the browser drops and loads again opens at the place it showed, not
/// at the one its address names, and does not save that one over a newer position.
#[tokio::test]
async fn a_page_loaded_again_opens_at_the_place_it_showed() {
    let hub = TestHub::open();
    let answer = hub.get("/assets/reader.js", None).await;
    let reader = String::from_utf8(answer.body)
        .unwrap()
        .replace("\r\n", "\n");
    for part in [
        "history.replaceState(Object.assign({}, history.state, { sgReading }), \"\");",
        "if (!going) {\n          noteShown();\n        }\n        leave();",
        "if (!leaving) {\n      noteShown();",
        "scrollToPlace(kept.block, offset);",
        "if (!atSaved) {\n        holdAt(kept.block, kept.offset);",
    ] {
        assert!(reader.contains(part), "{part} missing in reader.js");
    }
}

#[tokio::test]
async fn a_token_holds_at_most_two_calls() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let uri = "/api/sync?since=0&wait=5";
    let third = async {
        pause(200).await;
        timed(hub.get(uri, Some(&olga.token))).await.1
    };
    let ((_, first), (_, second), third) = tokio::join!(
        timed(hub.get(uri, Some(&olga.token))),
        timed(hub.get(uri, Some(&olga.token))),
        third
    );
    assert!(first >= 5 * SECOND && second >= 5 * SECOND);
    assert!(third < AT_ONCE, "answered at once: {third:?}");
    // Released when answered.
    let (_, again) = timed(hub.get("/api/sync?since=0&wait=1", Some(&olga.token))).await;
    assert!(again >= SECOND);
}

#[tokio::test]
async fn shutting_down_answers_the_held_calls() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let held = hub.get("/api/sync?since=0&wait=10", Some(&olga.token));
    let close = async {
        pause(300).await;
        hub.state.close_held();
    };
    let ((answer, took), ()) = tokio::join!(timed(held), close);
    assert_eq!(answer.status, StatusCode::OK);
    assert!(took < 3 * SECOND, "{took:?}");
    // Nothing is held any more.
    let (_, took) = timed(hub.get("/api/sync?since=0&wait=10", Some(&olga.token))).await;
    assert!(took < AT_ONCE, "{took:?}");
}

/// A debug build (the tests are one) takes the reader app's log lines: its pages
/// load `debuglog.js`, and `POST /debug/log` writes each line of the body into the
/// hub's log, control characters dropped. A release build has neither.
#[tokio::test]
async fn debug_builds_log_the_reader_apps_lines() {
    let hub = TestHub::open();
    for path in [
        format!("/r/{}", pub_id(1)),
        "/signin".into(),
        "/mail".into(),
    ] {
        let page = hub.get(&path, None).await;
        let html = String::from_utf8(page.body).unwrap();
        assert_eq!(
            html.contains(r#"<meta name="sg-log" content="/debug/log">"#),
            cfg!(debug_assertions),
            "{html}"
        );
        assert_eq!(
            html.contains(r#"<script src="/assets/debuglog.js"></script>"#),
            cfg!(debug_assertions)
        );
    }

    let capture = common::Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=info",
        shelfgauge::logging::LogFormat::Text,
        false,
    ));
    let answer = hub
        .call_with(
            Method::POST,
            "/debug/log",
            None,
            Body::from("[ab12 0.500] sel start\u{1b}[31m\nsecond line\n"),
            |r| r.header(header::CONTENT_TYPE, "text/plain"),
        )
        .await;
    let log = capture.text();
    if cfg!(debug_assertions) {
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let line = log
            .lines()
            .find(|l| l.contains("[ab12 0.500] sel start"))
            .unwrap_or_else(|| panic!("{log}"));
        assert!(line.contains("shelfgauge::client"), "{line}");
        assert!(line.contains("sel start[31m"), "{line}");
        assert!(log.contains("second line"), "{log}");
    } else {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert!(!log.contains("sel start"), "{log}");
    }
}

/// Who writes which record kind (V3 Phase 42): personal records only by the
/// account's devices (the library's computer is one of the owner's, never a
/// member's), deliveries and library keys only by the library, releases and the
/// profile only by devices (the library deletes a release it handled).
#[tokio::test]
async fn each_record_kind_has_its_writers() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let change = |kind: &str, data: Option<&[u8]>| json!({ "records": [{ "kind": kind, "id": "r1", "data": data.map(b64) }] });
    let by_library = async |account: &str, kind: &str, data: Option<&[u8]>| {
        hub.sync_as(&lib, account, Some(change(kind, data)))
            .await
            .status
    };
    let by_device = async |kind: &str, data: Option<&[u8]>| {
        hub.post("/api/sync", Some(&olga.token), change(kind, data))
            .await
            .status
    };
    let (ok, forbidden) = (StatusCode::OK, StatusCode::FORBIDDEN);
    let data: Option<&[u8]> = Some(b"sealed");

    assert_eq!(by_library(&olga.account, "p", data).await, forbidden);
    assert_eq!(by_library(&olga.account, "p", None).await, forbidden);
    assert_eq!(by_library(&lib.owner, "p", data).await, ok);
    assert_eq!(by_library(&olga.account, "delivery", data).await, ok);
    assert_eq!(by_library(&olga.account, "library_key", data).await, ok);
    assert_eq!(by_library(&olga.account, "profile", data).await, forbidden);
    assert_eq!(
        by_library(&olga.account, "shelf_release", data).await,
        forbidden
    );
    assert_eq!(by_library(&olga.account, "book_request", data).await, ok);

    assert_eq!(by_device("p", data).await, ok);
    assert_eq!(by_device("shelf_release", data).await, ok);
    assert_eq!(by_device("profile", data).await, ok);
    assert_eq!(by_device("book_request", data).await, ok);
    assert_eq!(by_device("delivery", data).await, forbidden);
    assert_eq!(by_device("delivery", None).await, forbidden);
    assert_eq!(by_device("library_key", data).await, forbidden);
    // The kinds of 0.25 are gone.
    for kind in ["shelf_item", "annotation", "position"] {
        assert_eq!(
            by_device(kind, data).await,
            StatusCode::BAD_REQUEST,
            "{kind}"
        );
    }
    // The library takes a handled release away.
    assert_eq!(by_library(&olga.account, "shelf_release", None).await, ok);
}

/// Add a device (V3 Phase 42): a member's device makes a pairing for its own account
/// after the password is checked; the new device gets the sealed payload, never the
/// password; a suspended account gets no code.
#[tokio::test]
async fn a_members_device_adds_another_with_the_password() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let pairing = |body: Value| hub.post("/api/pairings", Some(&olga.token), body);
    let payload = b64(b"slots under the one-time key");

    assert_eq!(
        pairing(json!({ "payload": payload })).await.error(),
        "bad_request",
        "the password is asked"
    );
    assert_eq!(
        pairing(json!({ "payload": payload, "login_key": b64(&[9; 32]) }))
            .await
            .error(),
        "invalid_login"
    );
    assert_eq!(
        pairing(json!({ "payload": "", "login_key": b64(&[1; 32]) }))
            .await
            .error(),
        "bad_request"
    );
    let made = pairing(json!({ "payload": payload, "login_key": b64(&[1; 32]) })).await;
    assert_eq!(made.status, StatusCode::CREATED);
    let secret = made.json()["secret"].as_str().unwrap().to_owned();
    let paired = hub
        .post("/api/pair", None, json!({ "secret": secret }))
        .await;
    assert_eq!(paired.status, StatusCode::CREATED);
    assert_eq!(paired.json()["payload"], payload);
    let tablet = issued(&paired);
    assert_eq!(tablet.account, olga.account);
    assert_eq!(
        hub.get("/api/account", Some(&tablet.token)).await.json()["role"],
        "reader"
    );

    let h = hub.state.hub();
    let account = h.account("olga", "smiths").unwrap().unwrap();
    assert!(
        h.set_account_suspended(&account, true, "a complaint", hub.now())
            .unwrap()
    );
    assert_eq!(
        pairing(json!({ "payload": payload, "login_key": b64(&[1; 32]) }))
            .await
            .error(),
        "suspended"
    );
}

/// The restore of a library's sealed backup (V3 Phase 42): a member's personal
/// records go back unchanged into an account that has none, in batches, and never
/// over what a device wrote.
#[tokio::test]
async fn a_backup_is_restored_only_into_an_empty_account() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let path = format!("/api/library/accounts/{}/restore", olga.account);
    let restore = |ids: &[&str]| {
        let records: Vec<Value> = (ids.iter())
            .map(|id| json!({ "id": id, "data": b64(id.as_bytes()) }))
            .collect();
        hub.post(&path, Some(&lib.token), json!({ "records": records }))
    };

    let first = restore(&["a", "b"]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.json());
    assert_eq!(first.json()["restored"], 2);
    assert_eq!(restore(&["c"]).await.status, StatusCode::OK);
    let pulled = hub.get("/api/sync", Some(&olga.token)).await.json();
    let restored = pulled["records"].as_array().unwrap();
    assert_eq!(restored.len(), 3);
    assert!(restored.iter().all(|r| r["kind"] == "p"));
    assert_eq!(restored[0]["data"], b64(b"a"));

    // A device wrote since: no more restoring over it.
    hub.post("/api/sync", Some(&olga.token), records(7)).await;
    assert_eq!(restore(&["d"]).await.error(), "not_empty");
    // Not by a device, nor into another library's account.
    assert_eq!(
        hub.post(&path, Some(&olga.token), json!({ "records": [] }))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let other = hub.library("joneses").await;
    assert_eq!(
        hub.post(&path, Some(&other.token), json!({ "records": [] }))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Nor into a suspended account.
    let anna = hub.member(&lib, "anna", 3).await;
    let h = hub.state.hub();
    let suspended = h.account("anna", "smiths").unwrap().unwrap();
    assert!(
        h.set_account_suspended(&suspended, true, "a complaint", hub.now())
            .unwrap()
    );
    assert_eq!(
        hub.post(
            &format!("/api/library/accounts/{}/restore", anna.account),
            Some(&lib.token),
            json!({ "records": [{ "id": "x", "data": b64(b"x") }] }),
        )
        .await
        .error(),
        "suspended"
    );
    // An account with a device's records from the start is never restored into.
    let ivan = hub.member(&lib, "ivan", 2).await;
    hub.post("/api/sync", Some(&ivan.token), records(1)).await;
    assert_eq!(
        hub.post(
            &format!("/api/library/accounts/{}/restore", ivan.account),
            Some(&lib.token),
            json!({ "records": [{ "id": "x", "data": b64(b"x") }] }),
        )
        .await
        .error(),
        "not_empty"
    );
}

/// The hub reader saves a reading position (and a finished mark) always after the
/// stored one (`changedAt`), as the library does, so a place read on the device wins
/// over a position pulled from a device whose clock runs ahead.
#[test]
fn reader_positions_are_saved_after_the_stored_one() {
    let js = include_str!("../assets/hub/hub.js");
    assert!(js.contains("updated_at: stored ? changedAt(stored) : now(),"));
    assert!(js.contains("position.updated_at = changedAt(position);"));
}

/// V3 Phase 45: a request the library marked `seen` stays open in the hub reader
/// (shown as asked, never asked for again), and the contact window comes with the
/// catalog's index, kept on the device.
#[test]
fn the_reader_keeps_seen_requests_open_and_keeps_the_window() {
    let showcase = include_str!("../assets/hub/showcase.js");
    let hub = include_str!("../assets/hub/hub.js");
    assert!(showcase.contains(r#"request.state === "pending" || request.state === "seen""#));
    assert!(showcase.contains("kept_at: keptAt, window: summary.window || null"));
    assert!(showcase.contains("export function windowText(window, now = new Date())"));
    assert!(hub.contains("if (!isOpenRequest(request)) {"));
    assert!(!hub.contains(r#"request.state !== "pending""#));
    assert!(!showcase.contains(r#"r.state === "pending""#));
}

/// The book card names the catalog's library first among its facts, and on a touch
/// screen the links there (genres, series) are not made finger-high boxes, which would
/// set wrapped lines far apart.
#[test]
fn the_book_card_names_its_library_and_keeps_its_facts_close() {
    let showcase = include_str!("../assets/hub/showcase.js");
    let library = showcase
        .find(r#"fact("Library", ...libraryLink());"#)
        .unwrap();
    assert!(library < showcase.find(r#"fact("Series", ...nodes);"#).unwrap());
    let css = include_str!("../assets/style.css").replace("\r\n", "\n");
    assert!(css.contains("\n  .facts dd a {\n    padding: 0.25rem 0;\n  }\n"));
    assert_eq!(css.matches(".facts dd a").count(), 1);
}

/// A copy another library shares is "from" that library on the Bookshelf, and its link
/// leads to the card in that library's catalog, not in the person's own one.
#[test]
fn a_shared_book_leads_to_the_library_that_shared_it() {
    let hub = include_str!("../assets/hub/hub.js");
    let showcase = include_str!("../assets/hub/showcase.js");
    assert!(hub.contains("await access.accessOf(p, item.from)"));
    assert!(!hub.contains("`from ${libraryName("));
    for part in [
        "return item.kind === store.LENT_KIND ? item.from || null : null;",
        "q.set(\"from\", library);",
        "!library || granted.has(library) ? await keptCatalog(account, library) : null",
        "return library ? `x/${library}/${path}` : path;",
    ] {
        assert!(showcase.contains(part), "{part} missing in showcase.js");
    }
}

/// The labels look the same everywhere: `.badge` is styled once, in style.css, their
/// icons are among the page's symbols, and Explore's marks of a book's state use it.
#[test]
fn the_labels_share_one_style_and_their_icons_exist() {
    let showcase = include_str!("../assets/hub/showcase.js");
    let hub = include_str!("../assets/hub/hub.js");
    let mail = include_str!("../assets/hub/mail.js");
    let css = include_str!("../assets/style.css").replace("\r\n", "\n");
    let hub_css = include_str!("../assets/hub/hub.css").replace("\r\n", "\n");
    let symbols = include_str!("../templates/partials/symbols.html");
    let books = include_str!("../templates/partials/books.html");
    assert_eq!(css.matches("\n.badge {").count(), 1);
    assert!(!hub_css.contains("\n.badge"));
    for icon in ["shelf", "wait", "problem", "lock", "mail", "done"] {
        assert!(
            symbols.contains(&format!(r#"<symbol id="i-{icon}""#)),
            "{icon}"
        );
    }
    for part in [
        r#"shelf: ["i-shelf", "on your shelf", "badge badge-own"],"#,
        r#"pending: ["i-wait", "asked", "badge"],"#,
        r#"refused: ["i-problem", "refused", "badge badge-problem"],"#,
        "const b = badge(bookState(entry).state);",
        "row.append(download, badge(state), note);",
    ] {
        assert!(showcase.contains(part), "{part} missing in showcase.js");
    }
    assert!(hub.contains("showcasePage({ el, icon, show,"));
    assert!(hub.contains(r#"{ class: "badge badge-own" }, icon("i-done"), "This device""#));
    assert!(mail.contains(r#"icon("problem"), "keys changed""#));
    assert!(mail.contains(r#"icon("mail"), "invitation""#));
    assert!(books.contains("#i-problem\"></use></svg>error</span>"));
    assert!(books.contains("#i-lock\"></use></svg>DRM</span>"));
}

/// A password body whose bundle holds the personal key generations `generations`.
fn password_with(byte: u8, generations: &[u32]) -> Value {
    let mut body = password_body(byte);
    body["generations"] = json!(generations);
    body
}

/// The `PUT /api/recovery` body of a code whose recovery login is all `byte`.
fn recovery_body(password: Option<u8>, byte: u8, generations: &[u32], rev: i64) -> Value {
    json!({
        "password": password.map(|p| b64(&[p; 32])),
        "recovery": {
            "login_key": b64(&[byte; 32]),
            "sealed": b64(&[byte; 60]),
            "generations": generations,
        },
        "rev": rev,
    })
}

#[tokio::test]
async fn the_bundle_tells_its_generations_and_the_recovery_copys() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let secret = hub.invite(&lib, None).await;
    let olga = hub
        .post(
            "/api/invites/redeem",
            None,
            json!({ "secret": secret, "name": "olga", "password": password_with(1, &[1]) }),
        )
        .await;
    let olga = issued(&olga);
    let bundle = hub.get("/api/bundle", Some(&olga.token)).await.json();
    assert_eq!(bundle["generations"], json!([1]));
    assert_eq!(bundle["recovery"], Value::Null);
    assert_eq!(bundle["recovery_rev"], 0);
    // Generation 0 and too many generations are refused.
    let bad = hub
        .post(
            "/api/password",
            Some(&olga.token),
            json!({ "login_key": b64(&[1; 32]), "new": password_with(2, &[0]), "rev": 1 }),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let many: Vec<u32> = (1..=65).collect();
    let bad = hub
        .post(
            "/api/password",
            Some(&olga.token),
            json!({ "login_key": b64(&[1; 32]), "new": password_with(2, &many), "rev": 1 }),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    // A recovery copy asks the current password and names the revision it read.
    let no_password = hub
        .send(
            Method::PUT,
            "/api/recovery",
            Some(&olga.token),
            recovery_body(None, 7, &[1], 0),
        )
        .await;
    assert_eq!(no_password.status, StatusCode::BAD_REQUEST);
    let wrong = hub
        .send(
            Method::PUT,
            "/api/recovery",
            Some(&olga.token),
            recovery_body(Some(9), 7, &[1], 0),
        )
        .await;
    assert_eq!(wrong.error(), "invalid_login");
    let set = hub
        .send(
            Method::PUT,
            "/api/recovery",
            Some(&olga.token),
            recovery_body(Some(1), 7, &[2, 1, 1], 0),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    let stale = hub
        .send(
            Method::PUT,
            "/api/recovery",
            Some(&olga.token),
            recovery_body(Some(1), 8, &[1], 0),
        )
        .await;
    assert_eq!(stale.error(), "bundle_changed");
    let bundle = hub.get("/api/bundle", Some(&olga.token)).await.json();
    assert_eq!(bundle["recovery"], json!({ "generations": [1, 2] }));
    assert_eq!(bundle["recovery_rev"], 1);
    // A password change keeps the copy: it is not under the password.
    let changed = hub
        .post(
            "/api/password",
            Some(&olga.token),
            json!({ "login_key": b64(&[1; 32]), "new": password_with(2, &[1, 2]), "rev": 1 }),
        )
        .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT);
    let bundle = hub.get("/api/bundle", Some(&olga.token)).await.json();
    assert_eq!(bundle["generations"], json!([1, 2]));
    assert_eq!(bundle["recovery"], json!({ "generations": [1, 2] }));
}

#[tokio::test]
async fn the_recovery_code_sets_a_new_password_and_keeps_the_devices() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let set = hub
        .send(
            Method::PUT,
            "/api/recovery",
            Some(&olga.token),
            recovery_body(Some(1), 7, &[1], 0),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    let open =
        |address: &str, code: u8| json!({ "address": address, "login_key": b64(&[code; 32]) });
    // A wrong code, an unknown address and an account without a code answer alike.
    let ivan = hub.member(&lib, "ivan", 2).await;
    for (address, code) in [("olga.smiths", 8), ("nobody.smiths", 7), ("ivan.smiths", 7)] {
        let answer = hub
            .post("/api/recover/open", None, open(address, code))
            .await;
        assert_eq!(answer.error(), "invalid_login", "{address}");
    }
    let _ = ivan;
    let opened = hub
        .post("/api/recover/open", None, open("olga.smiths", 7))
        .await;
    assert_eq!(opened.status, StatusCode::OK);
    assert_eq!(opened.json()["recovery"], b64(&[7; 60]));

    hub.advance(60);
    let mut body = open("olga.smiths", 7);
    body["password"] = password_with(5, &[1]);
    let recovered = hub.post("/api/recover", None, body.clone()).await;
    assert_eq!(
        recovered.status,
        StatusCode::CREATED,
        "{}",
        recovered.json()
    );
    let laptop = issued(&recovered);
    assert_eq!(laptop.account, olga.account);
    // The old password goes, the new one signs in; the phone stays signed in (S2) and
    // is told.
    assert_eq!(hub.login("olga.smiths", 1).await.error(), "invalid_login");
    assert_eq!(
        hub.login("olga.smiths", 5).await.status,
        StatusCode::CREATED
    );
    let pulled = hub.get("/api/sync", Some(&olga.token)).await.json();
    assert_eq!(
        pulled["password_changed"],
        json!({ "at": hub.now(), "via": "recovery", "device": laptop.id })
    );
    // The code still works (it is the person's until they make a new one).
    let mut again = body;
    again["password"] = password_with(6, &[1]);
    assert_eq!(
        hub.post("/api/recover", None, again).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn failed_recoveries_slow_down_as_sign_ins_do() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    hub.send(
        Method::PUT,
        "/api/recovery",
        Some(&olga.token),
        recovery_body(Some(1), 7, &[1], 0),
    )
    .await;
    let mut limited = false;
    for _ in 0..20 {
        let answer = hub
            .post(
                "/api/recover/open",
                None,
                json!({ "address": "olga.smiths", "login_key": b64(&[8; 32]) }),
            )
            .await;
        if answer.status == StatusCode::TOO_MANY_REQUESTS {
            assert!(answer.headers.contains_key(header::RETRY_AFTER));
            limited = true;
            break;
        }
        assert_eq!(answer.error(), "invalid_login");
    }
    assert!(limited, "failed recoveries are slowed down");
}

#[tokio::test]
async fn after_a_reset_an_older_device_sets_the_password_without_the_current_one() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let reset_body = |byte: u8, rev: i64| json!({ "new": password_with(byte, &[1]), "rev": rev });
    // Without a reset: refused (the current password is the way).
    let refused = hub
        .post(
            "/api/password/after-reset",
            Some(&olga.token),
            reset_body(3, 1),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    hub.advance(60);
    let secret = hub.invite(&lib, Some(&olga.account)).await;
    let admins = issued(&hub.redeem(&secret, None, 5).await);
    let rev = hub.get("/api/bundle", Some(&olga.token)).await.json()["rev"]
        .as_i64()
        .unwrap();
    // The device that redeemed the link (the admin may hold it) cannot.
    let refused = hub
        .post(
            "/api/password/after-reset",
            Some(&admins.token),
            reset_body(4, rev),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // The phone signed in before the reset can, once.
    hub.advance(60);
    let set = hub
        .post(
            "/api/password/after-reset",
            Some(&olga.token),
            reset_body(3, rev),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    assert_eq!(hub.login("olga.smiths", 5).await.error(), "invalid_login");
    assert_eq!(
        hub.login("olga.smiths", 3).await.status,
        StatusCode::CREATED
    );
    let pulled = hub.get("/api/sync", Some(&admins.token)).await.json();
    assert_eq!(
        pulled["password_changed"],
        json!({ "at": hub.now(), "via": "device", "device": olga.id })
    );
    let again = hub
        .post(
            "/api/password/after-reset",
            Some(&olga.token),
            reset_body(6, rev + 1),
        )
        .await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
    assert_eq!(
        hub.get("/api/bundle", Some(&olga.token)).await.json()["generations"],
        json!([1])
    );
}

#[tokio::test]
async fn an_account_the_admin_deletes_stays_read_only_until_its_date() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let ivan = hub.member(&lib, "ivan", 2).await;
    let account = |id: &str| format!("/api/library/accounts/{id}");
    let deleted = hub.delete(&account(&olga.account), &lib.token).await;
    let delete_at = hub.now() + 14 * 86_400;
    assert_eq!(deleted.json()["delete_at"], delete_at);
    // Deleting again keeps the first date.
    hub.advance(86_400);
    assert_eq!(
        hub.delete(&account(&olga.account), &lib.token).await.json()["delete_at"],
        delete_at
    );
    // The devices see the date and may read, sign in and change the password; new
    // marks and requests are refused.
    let me = hub.get("/api/account", Some(&olga.token)).await.json();
    assert_eq!(me["delete_at"], delete_at);
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    let push = hub
        .post(
            "/api/sync",
            Some(&olga.token),
            json!({ "records": [{ "kind": "p", "id": "a1", "data": b64(b"note") }] }),
        )
        .await;
    assert_eq!(push.error(), "deleting");
    assert_eq!(
        hub.login("olga.smiths", 1).await.status,
        StatusCode::CREATED
    );
    let members = hub
        .get("/api/library/accounts", Some(&lib.token))
        .await
        .json();
    let row = (members["accounts"].as_array().unwrap().iter())
        .find(|a| a["id"] == olga.account.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["delete_at"], delete_at);
    // Only the admin cancels.
    assert_eq!(
        hub.post(
            &format!("{}/keep", account(&olga.account)),
            Some(&olga.token),
            json!({})
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    let kept = hub
        .post(
            &format!("{}/keep", account(&olga.account)),
            Some(&lib.token),
            json!({}),
        )
        .await;
    assert_eq!(kept.status, StatusCode::NO_CONTENT);
    assert_eq!(
        hub.get("/api/account", Some(&olga.token)).await.json()["delete_at"],
        Value::Null
    );
    let push = hub
        .post(
            "/api/sync",
            Some(&olga.token),
            json!({ "records": [{ "kind": "p", "id": "a1", "data": b64(b"note") }] }),
        )
        .await;
    assert_eq!(push.status, StatusCode::OK);
    // Marked again, the account goes at its date, not before.
    hub.delete(&account(&olga.account), &lib.token).await;
    let due = hub.now() + 14 * 86_400;
    hub.state.hub().expire(due - 1).unwrap();
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::OK
    );
    hub.state.hub().expire(due).unwrap();
    assert_eq!(
        hub.get("/api/sync", Some(&olga.token)).await.status,
        StatusCode::UNAUTHORIZED
    );
    // Leaving meanwhile is at once and allowed while deleting.
    hub.delete(&account(&ivan.account), &lib.token).await;
    let left = hub
        .send(
            Method::DELETE,
            "/api/account",
            Some(&ivan.token),
            json!({ "login_key": b64(&[2; 32]) }),
        )
        .await;
    assert_eq!(left.status, StatusCode::NO_CONTENT);
    assert_eq!(hub.login("ivan.smiths", 2).await.error(), "invalid_login");
}

#[tokio::test]
async fn without_a_delay_the_admins_delete_is_at_once() {
    let hub = TestHub::new(|c| c.libraries.deletion_delay_days = 0);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let deleted = hub
        .delete(
            &format!("/api/library/accounts/{}", olga.account),
            &lib.token,
        )
        .await;
    assert_eq!(deleted.json()["delete_at"], Value::Null);
    assert_eq!(hub.login("olga.smiths", 1).await.error(), "invalid_login");
}

#[tokio::test]
async fn the_admin_sees_when_a_members_account_expires() {
    let hub = TestHub::new(|c| c.libraries.expiry_days = 365);
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let _ = olga;
    let members = hub
        .get("/api/library/accounts", Some(&lib.token))
        .await
        .json();
    let accounts = members["accounts"].as_array().unwrap();
    assert_eq!(accounts[0]["expires_at"], Value::Null, "the owner's");
    assert_eq!(accounts[1]["active_at"], hub.now());
    assert_eq!(accounts[1]["expires_at"], hub.now() + 365 * 86_400);
    assert_eq!(
        accounts[1]["expiry_warning_at"],
        hub.now() + (365 - 30) * 86_400
    );
    let info = hub.get("/api/info", None).await.json();
    assert_eq!(info["limits"]["expiry_warning_days"], 30);
    assert_eq!(info["limits"]["deletion_delay_days"], 14);
}

#[tokio::test]
async fn a_trusted_recovery_code_is_written_by_devices_for_the_library() {
    let hub = TestHub::open();
    let lib = hub.library("smiths").await;
    let olga = hub.member(&lib, "olga", 1).await;
    let record =
        json!({ "records": [{ "kind": "recovery_code", "id": "code", "data": b64(b"sealed") }] });
    let by_library = hub.sync_as(&lib, &olga.account, Some(record.clone())).await;
    assert_eq!(by_library.status, StatusCode::FORBIDDEN);
    let by_device = hub.post("/api/sync", Some(&olga.token), record).await;
    assert_eq!(by_device.status, StatusCode::OK);
    let pulled = hub.sync_as(&lib, &olga.account, None).await.json();
    assert!((pulled["records"].as_array().unwrap().iter()).any(|r| r["kind"] == "recovery_code"));
}

#[tokio::test]
async fn the_reader_recovers_without_handing_the_key_to_a_reset_password() {
    let hub = TestHub::open();
    // Checked out with CRLF on Windows: the multi-line checks expect LF.
    let text = async |name: &str| {
        String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
            .unwrap()
            .replace("\r\n", "\n")
    };
    let account = text("account.js").await;
    // The code's keys come from the core (WASM); its copy is sealed under its own
    // wrapping key, never under the password's, and the hub learns only its login.
    for part in [
        "const keys = module.recoveryKeys(grouped);",
        r#"const sealed = await c.sealSlots(keys.wrapping, "recovery", c.encodeSlots(slots));"#,
        r#"recovery: { login_key: c.base64url(keys.login), sealed: c.base64url(sealed), generations: personalGenerations(slots) },"#,
        r#"const changed = await store.api("password/after-reset", store.json("POST", { new: next.body, rev }), p.token);"#,
        r#"const response = await store.api("recover", store.json("POST", body));"#,
        // A reset link's password seals the personal key only with a code the person
        // trusted to the library (S3, decision 6 of Phase 43).
        r#"if (preview.kind === "reset" && preview.payload.recovery_code) {"#,
        r#"await store.write(p, "recovery_code", "code", { code, updated_at: Math.floor(Date.now() / 1000) });"#,
        "generations: personalGenerations(slots),",
        "return (await wasm()).writeExport(fullAddress(p), Math.floor(Date.now() / 1000), JSON.stringify(records));",
    ] {
        assert!(account.contains(part), "{part} missing in account.js");
    }
    let store = text("store.js").await;
    for part in [
        "export async function moveOlder(p) {",
        "export async function forgetOlder(p) {",
        // Records pulled before a generation came are opened once it does.
        "await reopenKept(p);",
        "const g = generation(p, c.personalKeyId(r.data));",
        r#"if (code === "deleting") {"#,
    ] {
        assert!(store.contains(part), "{part} missing in store.js");
    }
    let reader = text("hub.js").await;
    for part in [
        r#"} else if (route === "/recover") {"#,
        "Trust the code to the library: the admin of ${libraryName(p)} will be able to read your personal data",
        r#"smallForm("Set a new password on this device", [pw, again], "Set password","#,
        r#"smallForm("Start my notes anew", [current, pw], "Start anew","#,
        r#"el("button", { type: "button", class: "danger" }, "Forget old data")"#,
        r#"el("button", { type: "button" }, "Export personal data")"#,
        "will delete your account ${shortAddress(p)} on ${deviceDate(info.delete_at)}",
    ] {
        assert!(reader.contains(part), "{part} missing in hub.js");
    }
    // The page itself is served by the hub.
    assert_eq!(hub.get("/recover", None).await.status, StatusCode::OK);
}

// V3 Phase 44: registration and probation.

const DAY: i64 = 86_400;

/// A library created from the client address `client` (through a trusted proxy on
/// 127.0.0.1), with the proof of work the hub asks for.
async fn library_from(hub: &TestHub, client: &'static str, handle: &str) -> Answer {
    let mut body = json!({ "handle": handle, "owner_name": "admin" });
    if let Some((challenge, nonces)) = hub.solved_challenge().await {
        body["challenge"] = json!(challenge);
        body["nonces"] = json!(nonces);
    }
    hub.call_with(
        Method::POST,
        "/api/libraries",
        None,
        Body::from(body.to_string()),
        move |r| {
            r.header(header::CONTENT_TYPE, "application/json")
                .header("x-forwarded-for", client)
        },
    )
    .await
}

#[tokio::test]
async fn a_new_library_pays_with_a_proof_of_work_spent_once() {
    let hub = TestHub::new(|c| c.libraries.registration_pow = 4);
    let without = hub
        .post(
            "/api/libraries",
            None,
            json!({ "handle": "smiths", "owner_name": "admin" }),
        )
        .await;
    assert_eq!(without.status, StatusCode::FORBIDDEN);
    assert_eq!(without.error(), "invalid_proof");

    let challenge = hub.get("/api/libraries/challenge", None).await.json();
    assert_eq!(challenge["bits"], 4);
    assert_eq!(challenge["puzzles"], 16);
    assert_eq!(challenge["expires_at"], T0 + 300);
    let text = challenge["challenge"].as_str().unwrap().to_owned();
    let bytes = URL_SAFE_NO_PAD.decode(&text).unwrap();
    let nonces = shelfgauge_core::pow::solve(&bytes, 4).unwrap().to_vec();
    let body = |handle: &str, nonces: &[u64]| json!({ "handle": handle, "owner_name": "admin", "challenge": text, "nonces": nonces });
    // Wrong nonces spend nothing.
    let mut wrong = nonces.clone();
    wrong[3] = wrong[3].wrapping_add(1);
    if !shelfgauge_core::pow::check(&bytes, &wrong, 4) {
        let refused = hub
            .post("/api/libraries", None, body("smiths", &wrong))
            .await;
        assert_eq!(refused.error(), "invalid_proof");
    }
    // A refused creation (a taken handle) does not spend the challenge either.
    hub.library("browns").await;
    let taken = hub
        .post("/api/libraries", None, body("browns", &nonces))
        .await;
    assert_eq!(taken.error(), "handle_taken");
    let created = hub
        .post("/api/libraries", None, body("smiths", &nonces))
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json());
    let again = hub
        .post("/api/libraries", None, body("joneses", &nonces))
        .await;
    assert_eq!(again.error(), "invalid_proof", "a challenge is spent once");

    // Too late.
    let late = hub.solved_challenge().await.unwrap();
    hub.advance(300);
    let answer = hub
        .post(
            "/api/libraries",
            None,
            json!({ "handle": "joneses", "owner_name": "admin", "challenge": late.0, "nonces": late.1 }),
        )
        .await;
    assert_eq!(answer.error(), "invalid_proof");
}

#[tokio::test]
async fn invite_registration_asks_no_proof_and_closed_registration_refuses_even_an_invite() {
    let hub = TestHub::new(|c| {
        c.libraries.registration = Registration::Invite;
        c.libraries.registration_pow = 8;
    });
    let challenge = hub.get("/api/libraries/challenge", None).await.json();
    assert_eq!(challenge["bits"], 0);
    assert!(challenge["challenge"].is_null());
    let (code, _) = hub.state.hub().invite(hub.now()).unwrap();
    std::fs::write(
        hub.dir.path().join("hub.toml"),
        "[libraries]\nregistration = \"closed\"\n",
    )
    .unwrap();
    hub.state.reload().unwrap();
    let refused = hub.get("/api/libraries/challenge", None).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.error(), "registration_closed");
    let closed = hub.try_create_library(Some(code.as_str()), "smiths").await;
    assert_eq!(closed.error(), "registration_closed");
    assert_eq!(
        hub.get("/api/info", None).await.json()["registration"],
        "closed"
    );
    // The code was not used up. The file is written in place: its mode stays.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let path = hub.dir.path().join("hub.toml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    hub.state
        .hub()
        .set_registration(Registration::Invite, "open again", hub.now())
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(hub.dir.path().join("hub.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o640);
    }
    let text = std::fs::read_to_string(hub.dir.path().join("hub.toml")).unwrap();
    assert!(text.contains("registration = \"invite\""), "{text}");
    hub.state.reload().unwrap();
    let created = hub.try_create_library(Some(code.as_str()), "smiths").await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json());
}

#[tokio::test]
async fn a_flood_raises_the_bits_and_then_pauses_registration() {
    let hub = TestHub::new(|c| {
        c.libraries.registration_pow = 1;
        c.libraries.new_libraries_per_hour = 4;
    });
    let bits = || async {
        let answer = hub.get("/api/libraries/challenge", None).await;
        (answer.status, answer.json()["bits"].clone(), answer)
    };
    assert_eq!(bits().await.1, 1);
    hub.library("one").await;
    hub.library("two").await;
    assert_eq!(bits().await.1, 2, "half of the hour's limit");
    hub.library("three").await;
    assert_eq!(bits().await.1, 3, "three quarters");
    hub.advance(600);
    hub.library("four").await;
    let (status, _, paused) = bits().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(paused.error(), "registration_paused");
    assert_eq!(paused.headers[header::RETRY_AFTER], "3000");
    let refused = hub.try_create_library(None, "five").await;
    assert_eq!(refused.error(), "registration_paused");
    // The first of the hour's libraries is an hour old: one more may come.
    hub.advance(3000);
    assert_eq!(bits().await.0, StatusCode::OK);
    hub.library("five").await;
    // The pace is counted from the database: a new hub (a restart) sees it.
    let restarted = Hub::with_config(hub.dir.path(), hub.state.config().as_ref().clone()).unwrap();
    let count = restarted.counts(hub.now()).unwrap();
    assert_eq!(count.registrations_hour, 2, "four and five");
    assert_eq!(count.new_libraries_day, 5);
}

#[tokio::test]
async fn the_deny_list_and_the_operators_pause_refuse_registrations() {
    let hub = TestHub::new(|c| c.server.trusted_proxies = vec!["127.0.0.1".into()]);
    let operator = hub.state.hub();
    assert!(
        operator
            .set_denied("192.0.2.0/24", true, "spam", hub.now())
            .unwrap()
    );
    assert!(
        !operator
            .set_denied("192.0.2.0/24", true, "spam", hub.now())
            .unwrap()
    );
    let denied = library_from(&hub, "192.0.2.77", "smiths").await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(denied.error(), "registration_denied");
    let allowed = library_from(&hub, "192.0.3.1", "smiths").await;
    assert_eq!(allowed.status, StatusCode::CREATED);
    // Only the network is kept, during probation.
    let library = operator.libraries().unwrap().pop().unwrap();
    assert_eq!(
        library.standing.reg_network.as_deref(),
        Some("192.0.3.0/24")
    );

    operator
        .set_registration_pause(Some(hub.now() + 7200), "a flood", hub.now())
        .unwrap();
    let paused = library_from(&hub, "192.0.3.1", "joneses").await;
    assert_eq!(paused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(paused.headers[header::RETRY_AFTER], "7200");
    operator
        .set_registration_pause(None, "over", hub.now())
        .unwrap();
    assert!(
        operator
            .set_denied("192.0.2.0/24", false, "fine", hub.now())
            .unwrap()
    );
    let created = library_from(&hub, "192.0.2.77", "joneses").await;
    assert_eq!(created.status, StatusCode::CREATED);
    let actions: Vec<String> = (operator.log_entries(None, 10).unwrap().into_iter())
        .map(|e| e.action)
        .collect();
    for action in [
        "deny-add",
        "registration-pause",
        "registration-resume",
        "deny-remove",
    ] {
        assert!(actions.iter().any(|a| a == action), "{actions:?}");
    }
}

#[tokio::test]
async fn lookalike_handles_are_refused_but_not_a_librarys_own() {
    let hub = TestHub::open();
    let smiths = hub.library("smiths").await;
    hub.library("rnodern").await;
    for handle in ["sm1ths", "smlths", "smi-ths", "modern"] {
        let answer = hub.try_create_library(None, handle).await;
        assert_eq!(answer.error(), "handle_taken", "{handle}");
    }
    let change = |handle: &str| {
        hub.post(
            "/api/library/handle",
            Some(&smiths.token),
            json!({ "handle": handle }),
        )
    };
    assert_eq!(change("modern").await.error(), "handle_taken");
    // Its own lookalike is no other library's (before its first use).
    assert_eq!(change("sm1ths").await.status, StatusCode::NO_CONTENT);
    assert_eq!(change("smiths").await.status, StatusCode::NO_CONTENT);
    // Member names are not folded (decision 4).
    hub.member(&smiths, "olga", 1).await;
    hub.member(&smiths, "0lga", 2).await;
}

#[tokio::test]
async fn probation_caps_bytes_members_and_invites() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 14;
        c.libraries.probation_max_bytes = 2048;
        c.libraries.probation_max_members = 3;
        c.libraries.probation_invites_per_day = 1;
        c.libraries.invites_per_day = 2;
        c.limits.max_blob_bytes = 1024;
    });
    let lib = hub.library("smiths").await;
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["probation_until"], T0 + 14 * DAY);
    assert_eq!(state["quotas"]["max_bytes"], 2048);
    assert_eq!(state["quotas"]["max_accounts"], 3);
    assert_eq!(state["invites_per_day"], 1);

    let put = |path: &'static str| {
        let token = lib.token.clone();
        let hub = &hub;
        async move {
            hub.put(
                &format!("/api/pub/{}/{path}", pub_id(1)),
                &token,
                blob(1000, 0),
            )
            .await
        }
    };
    assert_eq!(put("manifest").await.status, StatusCode::CREATED);
    assert_eq!(put("p/0").await.status, StatusCode::CREATED);
    assert_eq!(put("p/1").await.error(), "quota_exceeded");

    let olga = hub.member(&lib, "olga", 1).await;
    let second = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(second.error(), "invite_limit");
    let wait: i64 = second.headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(wait, DAY - T0 % DAY);
    // A password reset is not a new member's invite.
    hub.invite(&lib, Some(&olga.account)).await;
    hub.advance(DAY);
    hub.member(&lib, "ivan", 2).await;
    hub.advance(DAY);
    let full = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await;
    assert_eq!(
        full.error(),
        "quota_exceeded",
        "three accounts in probation"
    );

    // After probation: the library's quotas, two invites a day.
    hub.advance(12 * DAY);
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert!(state["probation_until"].is_null());
    assert_eq!(state["quotas"]["max_bytes"], 0);
    assert_eq!(state["quotas"]["max_accounts"], 16);
    assert_eq!(put("p/1").await.status, StatusCode::CREATED);
    hub.member(&lib, "anna", 3).await;
    hub.member(&lib, "petr", 4).await;
    let third = hub
        .post(
            "/api/library/invites",
            Some(&lib.token),
            json!({ "payload": b64(b"p") }),
        )
        .await;
    assert_eq!(third.error(), "invite_limit");
}

#[tokio::test]
async fn unused_libraries_go_after_a_week_and_free_their_handles() {
    let hub = TestHub::new(|c| {
        c.server.trusted_proxies = vec!["127.0.0.1".into()];
        c.libraries.probation_days = 14;
    });
    let unused = library_from(&hub, "192.0.2.1", "smiths").await.json();
    let unused_token = unused["token"].as_str().unwrap().to_owned();
    let used = library_from(&hub, "192.0.2.2", "joneses").await.json();
    let used = Lib {
        id: used["library"].as_str().unwrap().to_owned(),
        token: used["token"].as_str().unwrap().to_owned(),
        owner: used["owner"].as_str().unwrap().to_owned(),
        handle: "joneses".to_owned(),
    };
    hub.member(&used, "olga", 1).await;
    let published = hub.library("browns").await;
    let put = hub
        .put(
            &format!("/api/pub/{}/manifest", pub_id(1)),
            &published.token,
            blob(10, 0),
        )
        .await;
    assert_eq!(put.status, StatusCode::CREATED);
    let catalog_only = hub.library("greens").await;
    let catalog = hub
        .put("/api/catalog/c/1", &catalog_only.token, catalog_blob(50, 2))
        .await;
    assert_eq!(catalog.status, StatusCode::CREATED, "{}", catalog.json());

    let state = hub
        .get("/api/library/state", Some(&unused_token))
        .await
        .json();
    assert_eq!(state["unused_delete_at"], T0 + 7 * DAY);
    assert_eq!(state["first_used"], false);
    let state = hub
        .get("/api/library/state", Some(&used.token))
        .await
        .json();
    assert!(state["unused_delete_at"].is_null());

    hub.state.hub().expire(T0 + 7 * DAY - 1).unwrap();
    assert_eq!(hub.state.hub().libraries().unwrap().len(), 4);
    hub.advance(7 * DAY);
    hub.state.hub().expire(hub.now()).unwrap();
    let left = hub.state.hub().libraries().unwrap();
    assert_eq!(
        left.len(),
        2,
        "the unused one and the catalog-only one are gone"
    );
    assert_eq!(
        hub.get("/api/library/state", Some(&unused_token))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // Its handle was never held: free at once.
    hub.library("smiths").await;
    // The network of the used one is kept during its probation, then erased.
    let network = |hub: &TestHub| {
        (hub.state.hub().libraries().unwrap().into_iter())
            .find(|l| l.standing.created_at == T0)
            .and_then(|l| l.standing.reg_network)
    };
    assert_eq!(network(&hub).as_deref(), Some("192.0.2.0/24"));
    hub.advance(7 * DAY);
    hub.state.hub().expire(hub.now()).unwrap();
    assert_eq!(network(&hub), None);
}

#[tokio::test]
async fn the_handle_of_a_deleted_library_is_held_by_its_standing() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 1;
        c.libraries.established_active_days = 3;
        c.libraries.handle_reuse_days = 10;
        c.libraries.name_reuse_days = 5;
    });
    let smiths = hub.library("smiths").await;
    hub.member(&smiths, "olga", 1).await;
    // A library whose devices are online, but never its own token.
    let joneses = hub.library("joneses").await;
    let anna = hub.member(&joneses, "anna", 1).await;
    for _ in 0..3 {
        hub.get("/api/library/state", Some(&smiths.token)).await;
        hub.get("/api/account", Some(&anna.token)).await;
        hub.advance(DAY);
    }
    // joneses' own token was online on its first day only (creating the invite).
    let state = hub
        .get("/api/library/state", Some(&smiths.token))
        .await
        .json();
    assert_eq!(state["established"], false);
    hub.state.hub().expire(hub.now()).unwrap();
    let state = hub
        .get("/api/library/state", Some(&smiths.token))
        .await
        .json();
    assert_eq!(state["established"], true);
    let state = hub
        .get("/api/library/state", Some(&joneses.token))
        .await
        .json();
    assert_eq!(state["established"], false);
    assert_eq!(state["handle_held"], true, "it was used");
    let notices = &hub
        .get("/api/library/state", Some(&smiths.token))
        .await
        .json()["notices"];
    assert!(
        notices
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "established"),
        "{notices}"
    );

    let change = hub
        .post(
            "/api/library/handle",
            Some(&smiths.token),
            json!({ "handle": "smithies" }),
        )
        .await;
    assert_eq!(change.status, StatusCode::CONFLICT);
    assert_eq!(change.error(), "handle_held");
    // Deleted, both handles are retired with their lookalikes: the established one's
    // for `handle_reuse_days`, the used one's for `name_reuse_days`.
    assert_eq!(
        hub.delete("/api/library", &smiths.token).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.delete("/api/library", &joneses.token).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        hub.try_create_library(None, "smiths").await.error(),
        "handle_taken"
    );
    assert_eq!(
        hub.try_create_library(None, "sm1ths").await.error(),
        "handle_taken"
    );
    for handle in ["joneses", "smiths"] {
        hub.advance(5 * DAY - 1);
        hub.state.hub().expire(hub.now()).unwrap();
        assert_eq!(
            hub.try_create_library(None, handle).await.error(),
            "handle_taken",
            "{handle}"
        );
        hub.advance(1);
        hub.state.hub().expire(hub.now()).unwrap();
        hub.library(handle).await;
    }
}

#[tokio::test]
async fn a_changed_handle_counts_its_days_online_again() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 1;
        c.libraries.established_active_days = 3;
    });
    let lib = hub.library("smiths").await;
    let id = hub.state.hub().libraries().unwrap()[0].id;
    let active_days = || {
        hub.state.hub().flush_seen().unwrap();
        hub.state
            .hub()
            .library(id)
            .unwrap()
            .unwrap()
            .standing
            .active_days
    };
    // Online on two days: one more is missing.
    hub.get("/api/library/state", Some(&lib.token)).await;
    hub.advance(DAY);
    hub.get("/api/library/state", Some(&lib.token)).await;
    assert_eq!(active_days(), 2);

    // The same handle again is no change: the count stays.
    let same = hub
        .post(
            "/api/library/handle",
            Some(&lib.token),
            json!({ "handle": "smiths" }),
        )
        .await;
    assert_eq!(same.status, StatusCode::NO_CONTENT);
    assert_eq!(active_days(), 2);

    let change = hub
        .post(
            "/api/library/handle",
            Some(&lib.token),
            json!({ "handle": "smithies" }),
        )
        .await;
    assert_eq!(change.status, StatusCode::NO_CONTENT);
    assert_eq!(active_days(), 0);
    // The next request of the library's token is day 1 under the new handle.
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(active_days(), 1);
    assert_eq!(state["handle_held"], false);

    // The first use fixes the handle at once.
    hub.member(&lib, "olga", 1).await;
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["handle_held"], true);
    let change = hub
        .post(
            "/api/library/handle",
            Some(&lib.token),
            json!({ "handle": "smithsons" }),
        )
        .await;
    assert_eq!(change.error(), "handle_held");

    // Two more days online: not established before them, established after.
    hub.advance(DAY);
    hub.get("/api/library/state", Some(&lib.token)).await;
    hub.state.hub().expire(hub.now()).unwrap();
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["established"], false);
    hub.advance(DAY);
    hub.get("/api/library/state", Some(&lib.token)).await;
    hub.state.hub().expire(hub.now()).unwrap();
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["established"], true);
}

/// V3 Phase 54: every way a member's account ends holds its name for
/// `name_reuse_days`; the lookup says `gone`, the admin sees until when.
#[tokio::test]
async fn the_name_of_a_deleted_member_is_held() {
    let hub = TestHub::new(|c| {
        c.libraries.deletion_delay_days = 2;
        c.libraries.expiry_days = 60;
        c.libraries.name_reuse_days = 180;
        c.libraries.probation_days = 0;
        c.libraries.invites_per_day = 0;
        c.lookup.unknown_per_day = 4;
    });
    let lib = hub.library("smiths").await;
    let other = hub.library("joneses").await;
    let anna = hub.member(&other, "anna", 9).await;
    let names = ["leaver", "removed", "stopped", "idle"];
    let mut members = Vec::new();
    for name in names {
        members.push(hub.member(&lib, name, 1).await);
    }
    let lookup = |address: &'static str| {
        hub.post(
            "/api/lookup",
            Some(&anna.token),
            json!({ "address": address }),
        )
    };
    assert_eq!(lookup("idle.smiths").await.status, StatusCode::OK);
    // Left by themselves, deleted by the admin (after the delay), by the operator, and
    // after `expiry_days` without a request.
    let left = hub
        .send(
            Method::DELETE,
            "/api/account",
            Some(&members[0].token),
            json!({ "login_key": b64(&[1; 32]) }),
        )
        .await;
    assert_eq!(left.status, StatusCode::NO_CONTENT);
    let removed = format!("/api/library/accounts/{}", members[1].account);
    hub.delete(&removed, &lib.token).await;
    let operator = hub.state.hub();
    let stopped = operator.account("stopped", "smiths").unwrap().unwrap();
    operator
        .delete_account_by_operator(&stopped, "spam", true, hub.now())
        .unwrap();
    let taken = |name: &'static str| {
        let (hub, lib) = (&hub, &lib);
        async move {
            let secret = hub.invite(lib, None).await;
            let answer = hub.redeem(&secret, Some(name), 2).await;
            let error = answer.status != StatusCode::CREATED;
            if error {
                assert_eq!(answer.error(), "name_taken");
            }
            error
        }
    };
    hub.advance(2 * DAY);
    operator.expire(hub.now()).unwrap();
    for _ in 0..3 {
        hub.advance(20 * DAY);
        hub.get("/api/account", Some(&lib.token)).await;
        hub.get("/api/account", Some(&anna.token)).await;
    }
    operator.expire(hub.now()).unwrap();
    for name in names {
        assert!(taken(name).await, "{name} is held");
    }
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    let held = state["held_names"].as_array().unwrap();
    assert_eq!(held.len(), 4, "{held:?}");
    assert_eq!(
        held[0],
        json!({ "name": "idle", "until": hub.now() + 180 * DAY })
    );
    let first = held.iter().find(|h| h["name"] == "leaver").unwrap();
    assert_eq!(first["until"], T0 + 180 * DAY);

    // The lookup tells a held name from one nobody had; both count as unknown.
    let gone = lookup("leaver.smiths").await;
    assert_eq!(
        (gone.status, gone.error()),
        (StatusCode::GONE, "gone".into())
    );
    assert_eq!(lookup("idle.smiths").await.error(), "gone");
    assert_eq!(lookup("nobody.smiths").await.error(), "no_such_address");
    assert_eq!(lookup("leaver.joneses").await.error(), "no_such_address");
    assert_eq!(
        lookup("leaver.smiths").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );

    // Free again after the term, for another account.
    hub.advance(118 * DAY - 1);
    hub.get("/api/account", Some(&lib.token)).await;
    operator.expire(hub.now()).unwrap();
    assert!(taken("leaver").await);
    hub.advance(1);
    operator.expire(hub.now()).unwrap();
    assert!(!taken("leaver").await);
    assert!(taken("idle").await);
}

/// `name_reuse_days = 0`: never given again; a deleted library's address says `gone`,
/// with those of its people.
#[tokio::test]
async fn held_for_good_and_the_addresses_of_a_deleted_library() {
    let hub = TestHub::new(|c| c.libraries.name_reuse_days = 0);
    let lib = hub.library("smiths").await;
    let used = hub.library("joneses").await;
    let anna = hub.member(&lib, "anna", 1).await;
    let olga = hub.member(&lib, "olga", 1).await;
    hub.member(&used, "ivan", 1).await;
    let left = hub
        .send(
            Method::DELETE,
            "/api/account",
            Some(&olga.token),
            json!({ "login_key": b64(&[1; 32]) }),
        )
        .await;
    assert_eq!(left.status, StatusCode::NO_CONTENT);
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(
        state["held_names"],
        json!([{ "name": "olga", "until": null }])
    );
    hub.delete("/api/library", &used.token).await;
    for address in ["joneses", "ivan.joneses", "olga.smiths"] {
        let answer = hub
            .post(
                "/api/lookup",
                Some(&anna.token),
                json!({ "address": address }),
            )
            .await;
        assert_eq!(answer.error(), "gone", "{address}");
    }
    hub.advance(5000 * DAY);
    hub.state.hub().expire(hub.now()).unwrap();
    assert_eq!(
        hub.try_create_library(None, "joneses").await.error(),
        "handle_taken"
    );
}

#[tokio::test]
async fn the_operator_establishes_ends_and_extends_probation() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 14;
        c.libraries.established_active_days = 1;
    });
    let lib = hub.library("smiths").await;
    hub.member(&lib, "olga", 1).await;
    let id = hub.state.hub().libraries().unwrap()[0].id;
    let operator = hub.state.hub();
    let end = operator
        .set_probation(id, None, "known to us", hub.now())
        .unwrap();
    assert_eq!(end, Some(hub.now()));
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert!(state["probation_until"].is_null());
    let end = operator
        .set_probation(id, Some(5), "watch it", hub.now())
        .unwrap();
    assert_eq!(end, Some(hub.now() + 5 * DAY));
    assert_eq!(
        operator.set_probation(999, None, "x", hub.now()).unwrap(),
        None
    );

    assert_eq!(
        operator
            .set_established(id, true, "official", hub.now())
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        operator
            .set_established(id, true, "official", hub.now())
            .unwrap(),
        Some(false)
    );
    let change = hub
        .post(
            "/api/library/handle",
            Some(&lib.token),
            json!({ "handle": "smithies" }),
        )
        .await;
    assert_eq!(change.error(), "handle_held");
    // The marks of the calls so far are written (every minute) before the reset; one
    // still in memory at a reset counts the reset's day, as a call later that day did
    // before Phase A.
    operator.flush_seen().unwrap();
    assert_eq!(
        operator
            .set_established(id, false, "not after all", hub.now())
            .unwrap(),
        Some(true)
    );
    // It counts its days again: the next sweep does not establish it at once.
    hub.advance(6 * DAY);
    operator.expire(hub.now()).unwrap();
    assert!(
        operator
            .library(id)
            .unwrap()
            .unwrap()
            .standing
            .established_at
            .is_none()
    );
    let kinds: Vec<String> =
        (hub.get("/api/library/state", Some(&lib.token)).await.json()["notices"]
            .as_array()
            .unwrap()
            .iter())
        .map(|n| n["kind"].as_str().unwrap().to_owned())
        .collect();
    for kind in [
        "probation_ended",
        "probation_extended",
        "established",
        "unestablished",
    ] {
        assert!(kinds.iter().any(|k| k == kind), "{kinds:?}");
    }
}

/// The operator's commands show the limits the hub enforces: during probation its
/// byte cap and accounts, after it the quotas.
#[tokio::test]
async fn the_operator_sees_the_limits_in_force_during_probation() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 14;
        c.libraries.probation_max_bytes = 2048;
        c.libraries.probation_max_members = 3;
        c.quotas.max_bytes = 1 << 20;
        c.limits.max_blob_bytes = 1024;
    });
    let lib = hub.library("smiths").await;
    let config = hub.state.config();
    let summary = hub.state.hub().libraries().unwrap().pop().unwrap();
    let (quotas, accounts) = summary.limits(&config, hub.now());
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!((quotas.max_bytes, accounts), (2048, 3));
    assert_eq!(state["quotas"]["max_bytes"], quotas.max_bytes);
    assert_eq!(state["quotas"]["max_accounts"], accounts);
    let (quotas, accounts) = summary.limits(&config, hub.now() + 14 * DAY);
    assert_eq!((quotas.max_bytes, accounts), (1 << 20, 16));
}

/// The library is told its limits now and after its time as a new one (V3 Phase
/// 56.11), its own quotas included, and its days online.
#[tokio::test]
async fn the_state_has_the_limits_now_and_after_probation() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_days = 14;
        c.libraries.probation_max_bytes = 2048;
        c.libraries.probation_max_members = 3;
        c.libraries.probation_invites_per_day = 1;
        c.libraries.invites_per_day = 2;
        c.libraries.established_active_days = 5;
        c.quotas.max_bytes = 1 << 20;
        c.quotas.max_publications = 300;
        c.limits.max_blob_bytes = 1024;
    });
    let lib = hub.library("smiths").await;
    let state = || hub.get("/api/library/state", Some(&lib.token));
    let new = json!({
        "max_bytes": 2048,
        "max_publications": 300,
        "max_accounts": 3,
        "invites_per_day": 1,
        "writes_out": false,
        "takes_requests": false,
    });
    let after = json!({
        "max_bytes": 1 << 20,
        "max_publications": 300,
        "max_accounts": 16,
        "invites_per_day": 2,
        "writes_out": true,
        "takes_requests": true,
    });
    let first = state().await.json();
    assert_eq!(first["limits"], new);
    assert_eq!(first["limits_after"], after);
    assert_eq!(first["established_active_days"], 5);

    // Its own quotas: below the cap of a new library in one, above the hub's in the other.
    let id = hub.state.hub().libraries().unwrap()[0].id;
    let own = shelfgauge::hub::LibraryQuotas {
        max_bytes: Some(1 << 30),
        max_publications: Some(7),
    };
    hub.state.hub().set_library_quotas(id, &own).unwrap();
    let with_own = state().await.json();
    assert_eq!(with_own["limits"]["max_bytes"], 2048);
    assert_eq!(with_own["limits"]["max_publications"], 7);
    assert_eq!(with_own["limits_after"]["max_bytes"], 1 << 30);
    assert_eq!(with_own["limits_after"]["max_publications"], 7);

    hub.advance(14 * DAY);
    let over = state().await.json();
    assert!(over["limits_after"].is_null());
    assert_eq!(over["limits"], with_own["limits_after"]);
    // What older libraries read stays, and says the same.
    for key in ["max_bytes", "max_publications", "max_accounts"] {
        assert_eq!(over["quotas"][key], over["limits"][key], "{key}");
    }
    assert_eq!(over["invites_per_day"], over["limits"]["invites_per_day"]);
    hub.advance(1);
    assert_eq!(state().await.json()["active_days"], 2);
}

/// 0 everywhere: no limit, no probation, no days to count.
#[tokio::test]
async fn the_state_of_a_hub_without_limits() {
    let hub = TestHub::new(|c| {
        c.libraries.unused_library_days = 0;
        c.libraries.established_active_days = 0;
        c.quotas.max_bytes = 0;
        c.quotas.max_publications = 0;
    });
    let lib = hub.library("smiths").await;
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert!(state["probation_until"].is_null());
    assert!(state["limits_after"].is_null());
    assert!(state["unused_delete_at"].is_null());
    assert_eq!(state["established_active_days"], 0);
    assert_eq!(state["limits"]["max_bytes"], 0);
    assert_eq!(state["limits"]["max_publications"], 0);
    assert_eq!(state["limits"]["invites_per_day"], 0);
    assert_eq!(state["limits"]["writes_out"], true);
    assert_eq!(state["limits"]["takes_requests"], true);
}

/// `probation_days = 0` means no probation everywhere, also for a library whose end the
/// operator had set by hand (V3 Phase 56.11).
#[tokio::test]
async fn a_hub_without_probation_has_none_also_with_an_end_set_by_hand() {
    let hub = TestHub::new(|c| {
        c.libraries.probation_max_members = 2;
        c.libraries.probation_invites_per_day = 1;
        c.libraries.established_active_days = 0;
    });
    let lib = hub.library("smiths").await;
    let id = hub.state.hub().libraries().unwrap()[0].id;
    // Nothing to extend here: the operator is told, the library is not.
    assert!(
        hub.state
            .hub()
            .set_probation(id, Some(5), "watch it", hub.now())
            .is_err()
    );
    // As written while the hub had one.
    rusqlite::Connection::open(hub.dir.path().join("hub.sqlite"))
        .unwrap()
        .execute(
            "UPDATE libraries SET probation_until = ?1",
            [hub.now() + 5 * DAY],
        )
        .unwrap();
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert!(state["probation_until"].is_null(), "{state}");
    assert!(state["notices"].as_array().unwrap().is_empty());
    assert_eq!(state["quotas"]["max_accounts"], 16);
    hub.member(&lib, "olga", 1).await;
    hub.member(&lib, "ivan", 2).await;
    assert_eq!(hub.state.hub().counts(hub.now()).unwrap().in_probation, 0);
    // The daily run sees it the same way.
    hub.state.hub().expire(hub.now()).unwrap();
    let state = hub.get("/api/library/state", Some(&lib.token)).await.json();
    assert_eq!(state["established"], true);
}

// V3 Phase 48: library keys, address lookup, the card.

mod lookup {
    use super::*;
    use shelfgauge_core::card::{
        Card, Found, KeyChange, KeySet, Signed, SignedJson, Verdict, judge,
    };
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};

    /// The hub's name as the test requests give it.
    const HUB: &str = "localhost:8743";

    /// A key set of `generation` made from `seed`, with its signing key.
    fn keys(generation: u32, seed: u8) -> (KeySet, SigningKey) {
        let signing = SigningKey::from_seed([seed; 32]);
        let set = KeySet::of(
            generation,
            &SealKey::from_seed([seed; 32]),
            &MailKey::from_seed([seed; 32]),
            &signing,
        );
        (set, signing)
    }

    fn card(lib: &Lib, generation: u32) -> Card {
        Card {
            at: T0,
            generation,
            handle: lib.handle.clone(),
            hub: HUB.into(),
            library: lib.id.clone(),
            mode: "closed".into(),
            name: "The Smiths".into(),
            description: "Old books of a family.".into(),
            languages: vec!["en".into()],
            ..Card::default()
        }
    }

    fn signed(card: &Card, signing: &SigningKey) -> Value {
        serde_json::to_value(SignedJson::from(&card.sign(signing))).unwrap()
    }

    fn binding(lib: &Lib) -> shelfgauge_core::card::Binding<'_> {
        shelfgauge_core::card::Binding {
            library: &lib.id,
            hub: HUB,
        }
    }

    async fn put_keys(hub: &TestHub, lib: &Lib, set: &KeySet, change: Option<&Signed>) -> Answer {
        let mut body = json!({ "keys": set });
        if let Some(change) = change {
            body["change"] = serde_json::to_value(SignedJson::from(change)).unwrap();
        }
        hub.send(Method::PUT, "/api/library/keys", Some(&lib.token), body)
            .await
    }

    async fn put_card(hub: &TestHub, lib: &Lib, body: Value) -> Answer {
        hub.send(Method::PUT, "/api/library/card", Some(&lib.token), body)
            .await
    }

    async fn lookup(hub: &TestHub, device: &Device, address: &str, since: Option<u32>) -> Answer {
        let mut body = json!({ "address": address });
        if let Some(since) = since {
            body["since"] = json!(since);
        }
        hub.post("/api/lookup", Some(&device.token), body).await
    }

    fn found(answer: &Answer) -> Found {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        serde_json::from_slice(&answer.body).unwrap()
    }

    #[tokio::test]
    async fn a_library_publishes_its_keys_and_card_and_is_looked_up() {
        let hub = TestHub::open();
        let smiths = hub.library("smiths").await;
        let brothers = hub.library("brothers").await;
        let olga = hub.member(&brothers, "olga", 1).await;

        // Before its keys: found, but it cannot be asked yet.
        let early = found(&lookup(&hub, &olga, "smiths", None).await);
        assert_eq!(early.library, smiths.id);
        assert_eq!((early.keys, early.card), (None, None));
        let answer = put_card(&hub, &smiths, json!({ "data": "AQ", "signature": "AA" })).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.json());
        let (set, signing) = keys(1, 1);
        let answer = put_card(&hub, &smiths, signed(&card(&smiths, 1), &signing)).await;
        assert_eq!(
            (answer.status, answer.error().as_str()),
            (StatusCode::CONFLICT, "key_change"),
            "a card before the keys"
        );

        let first = put_keys(&hub, &smiths, &set, None).await;
        assert_eq!(first.json()["put"], "first");
        let again = put_keys(&hub, &smiths, &set, None).await;
        assert_eq!(again.json()["put"], "same", "a resend writes nothing");
        let state = hub.get("/api/library/keys", Some(&smiths.token)).await;
        assert_eq!(state.json()["keys"]["generation"], 1);
        assert_eq!(state.json()["floor"], 0);
        let answer = put_card(&hub, &smiths, signed(&card(&smiths, 1), &signing)).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{}", answer.json());

        for form in [
            "smiths",
            "@smiths",
            "Smiths@localhost:8743",
            "@smiths@localhost:8743",
        ] {
            let looked = found(&lookup(&hub, &olga, form, None).await);
            assert_eq!(looked.keys.as_ref(), Some(&set), "{form}");
            let judged = judge(&looked, "smiths@localhost:8743", HUB, None, T0);
            assert_eq!(judged.verdict, Verdict::New, "{form}");
            assert_eq!(judged.card.unwrap().name, "The Smiths");
        }

        // A library's token and a request without a token do not look up (S34).
        let by_library = hub
            .post(
                "/api/lookup",
                Some(&smiths.token),
                json!({ "address": "brothers" }),
            )
            .await;
        assert_eq!(by_library.status, StatusCode::FORBIDDEN);
        let anonymous = hub
            .post("/api/lookup", None, json!({ "address": "brothers" }))
            .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
        // Members may not publish keys or cards.
        let answer = hub
            .send(
                Method::PUT,
                "/api/library/keys",
                Some(&olga.token),
                json!({ "keys": set }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unknown_addresses_are_told_honestly_and_cost_the_account() {
        let hub = TestHub::new(|c| c.lookup.unknown_per_day = 2);
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let anna = hub.member(&smiths, "anna", 2).await;

        // A person is found since V3 Phase 53 (their mail key); a pattern and other
        // hubs are refused without a lookup, not counted.
        let person = lookup(&hub, &olga, "anna.smiths", None).await;
        assert_eq!(person.json()["kind"], "person", "{}", person.json());
        for (address, code) in [
            ("*.smiths", "not_a_library"),
            ("smiths@other.example.org", "other_hub"),
            ("olga.smiths@other.example.org", "other_hub"),
            ("two@@ats", "bad_request"),
        ] {
            let answer = lookup(&hub, &olga, address, None).await;
            assert_eq!(answer.error(), code, "{address}");
        }
        for handle in ["nobody", "noone"] {
            let answer = lookup(&hub, &olga, handle, None).await;
            assert_eq!(
                (answer.status, answer.error().as_str()),
                (StatusCode::NOT_FOUND, "no_such_address")
            );
        }
        // The day's unknown answers are used up: every lookup of this account waits,
        // so a found library tells nothing a 404 would not.
        let answer = lookup(&hub, &olga, "smiths", None).await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(answer.headers.contains_key(header::RETRY_AFTER));
        // Another account has its own budget.
        found(&lookup(&hub, &anna, "smiths", None).await);

        // A suspended library is not found, and its accounts look nothing up (a
        // suspended library only reads).
        let brothers = hub.library("brothers").await;
        let ivan = hub.member(&brothers, "ivan", 3).await;
        let hub_ref = hub.state.hub();
        let id = hub_ref.libraries().unwrap()[0].id;
        hub_ref
            .set_library_suspended(id, true, "a complaint", hub.now())
            .unwrap();
        let answer = lookup(&hub, &ivan, "smiths", None).await;
        assert_eq!(answer.error(), "no_such_address");
        let answer = lookup(&hub, &anna, "brothers", None).await;
        assert_eq!(answer.error(), "suspended");
    }

    /// A library looks up another one to trust it (V3 Phase 56.4): its id and handle,
    /// nothing of a person; the limits of the look-ups, counted for the library apart
    /// from its people's.
    #[tokio::test]
    async fn a_library_looks_up_another_librarys_id_only() {
        let hub = TestHub::new(|c| c.lookup.unknown_per_day = 2);
        let smiths = hub.library("smiths").await;
        let brothers = hub.library("brothers").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let look = async |token: &str, address: &str| {
            hub.post(
                "/api/library/lookup",
                Some(token),
                json!({ "address": address }),
            )
            .await
        };
        for form in ["brothers", "@Brothers", "brothers@localhost:8743"] {
            let answer = look(&smiths.token, form).await;
            assert_eq!(
                answer.json(),
                json!({ "library": brothers.id, "handle": "brothers" }),
                "{form}"
            );
        }
        assert_eq!(
            look(&olga.token, "brothers").await.status,
            StatusCode::FORBIDDEN,
            "a device has its own lookup"
        );
        for (address, code) in [
            ("olga.smiths", "not_a_library"),
            ("*.brothers", "not_a_library"),
            ("brothers@other.example.org", "other_hub"),
            ("smiths", "bad_request"),
            ("two@@ats", "bad_request"),
        ] {
            assert_eq!(
                look(&smiths.token, address).await.error(),
                code,
                "{address}"
            );
        }
        // A suspended library is not found, as for a person.
        let admin = hub.state.hub();
        let id = admin.libraries().unwrap()[1].id;
        admin
            .set_library_suspended(id, true, "a complaint", hub.now())
            .unwrap();
        let answer = look(&smiths.token, "brothers").await;
        assert_eq!(answer.error(), "no_such_address");
        assert_eq!(
            look(&smiths.token, "nobody").await.status,
            StatusCode::NOT_FOUND
        );
        // The day's unknown answers are used up for the library, not for Olga.
        let answer = look(&smiths.token, "nobody").await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(answer.headers.contains_key(header::RETRY_AFTER));
        assert_eq!(
            lookup(&hub, &olga, "nobody", None).await.error(),
            "no_such_address"
        );
    }

    /// Found on staging: the lookup limits are kept by the account's number, and a
    /// new library made after the newest was deleted got its numbers, so its owner
    /// was refused lookups for the deleted account's day. Numbers are never given
    /// again (hub schema V11).
    #[tokio::test]
    async fn a_new_library_does_not_inherit_a_deleted_ones_limits() {
        let hub = TestHub::new(|c| c.lookup.unknown_per_day = 1);
        let smiths = hub.library("smiths").await;
        let brothers = hub.library("brothers").await;
        let ivan = hub.member(&brothers, "ivan", 1).await;
        assert_eq!(
            lookup(&hub, &ivan, "nobody", None).await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            lookup(&hub, &ivan, "smiths", None).await.status,
            StatusCode::TOO_MANY_REQUESTS
        );
        let hub_ref = hub.state.hub();
        let numbers = |hub_ref: &shelfgauge::hub::Hub| -> Vec<i64> {
            hub_ref.libraries().unwrap().iter().map(|l| l.id).collect()
        };
        let before = numbers(hub_ref);
        let newest = *before.iter().max().unwrap();
        assert!(hub_ref.delete_library(newest, hub.now()).unwrap());

        let cousins = hub.library("cousins").await;
        let petr = hub.member(&cousins, "petr", 2).await;
        let after = numbers(hub_ref);
        assert_eq!(
            found(&lookup(&hub, &petr, "smiths", None).await).library,
            smiths.id
        );
        assert!(
            *after.iter().max().unwrap() > newest,
            "{after:?} after {newest}"
        );
    }

    #[tokio::test]
    async fn lookups_per_hour_are_a_setting() {
        let hub = TestHub::new(|c| c.lookup.per_hour = 2);
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        found(&lookup(&hub, &olga, "smiths", None).await);
        found(&lookup(&hub, &olga, "smiths", None).await);
        let answer = lookup(&hub, &olga, "smiths", None).await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn new_keys_need_a_change_signed_by_the_current_ones() {
        let hub = TestHub::new(|c| c.lookup.max_key_changes = 2);
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let (k1, s1) = keys(1, 1);
        let (k2, s2) = keys(2, 2);
        let (k3, s3) = keys(3, 3);
        let (k4, _) = keys(4, 4);
        put_keys(&hub, &smiths, &k1, None).await;
        put_card(&hub, &smiths, signed(&card(&smiths, 1), &s1)).await;
        let pin = judge(
            &found(&lookup(&hub, &olga, "smiths", None).await),
            "smiths@localhost:8743",
            HUB,
            None,
            T0,
        )
        .pin
        .unwrap();

        // Unsigned, signed by another key, or naming other keys: refused (S35).
        let refused = |answer: Answer| {
            assert_eq!(
                (answer.status, answer.error()),
                (StatusCode::CONFLICT, "key_change".to_owned())
            )
        };
        refused(put_keys(&hub, &smiths, &k2, None).await);
        let forged = KeyChange::sign(&s2, &k1, &k2, &binding(&smiths), T0);
        refused(put_keys(&hub, &smiths, &k2, Some(&forged)).await);
        let to_k3 = KeyChange::sign(&s1, &k1, &k3, &binding(&smiths), T0);
        refused(put_keys(&hub, &smiths, &k2, Some(&to_k3)).await);
        let elsewhere = shelfgauge_core::card::Binding {
            library: &olga.account,
            hub: HUB,
        };
        let other_library = KeyChange::sign(&s1, &k1, &k2, &elsewhere, T0);
        refused(put_keys(&hub, &smiths, &k2, Some(&other_library)).await);

        let change = KeyChange::sign(&s1, &k1, &k2, &binding(&smiths), T0 + 5);
        let answer = put_keys(&hub, &smiths, &k2, Some(&change)).await;
        assert_eq!(answer.json()["put"], "changed");
        // The card named the old generation: gone until signed again.
        let looked = found(&lookup(&hub, &olga, "smiths", Some(1)).await);
        assert_eq!((looked.card, looked.changes.len()), (None, 1));
        let answer = put_card(&hub, &smiths, signed(&card(&smiths, 1), &s2)).await;
        assert_eq!(answer.error(), "invalid_card", "the old generation's card");
        put_card(&hub, &smiths, signed(&card(&smiths, 2), &s2)).await;
        let change = KeyChange::sign(&s2, &k2, &k3, &binding(&smiths), T0 + 9);
        put_keys(&hub, &smiths, &k3, Some(&change)).await;
        put_card(&hub, &smiths, signed(&card(&smiths, 3), &s3)).await;

        // A reader that pinned generation 1 follows both changes.
        let looked = found(&lookup(&hub, &olga, "smiths", Some(1)).await);
        assert_eq!(looked.changes.len(), 2);
        let judged = judge(&looked, "smiths@localhost:8743", HUB, Some(&pin), T0 + 10);
        assert_eq!(judged.verdict, Verdict::SignedChange { at: T0 + 9 });
        assert_eq!(judged.card.unwrap().generation, 3);
        let since_2 = found(&lookup(&hub, &olga, "smiths", Some(2)).await);
        assert_eq!(since_2.changes.len(), 1);

        // At most `max_key_changes` are kept.
        let change = KeyChange::sign(&s3, &k3, &k4, &binding(&smiths), T0 + 20);
        let answer = put_keys(&hub, &smiths, &k4, Some(&change)).await;
        assert_eq!(answer.error(), "quota_exceeded");
    }

    #[tokio::test]
    async fn a_card_must_verify_name_its_library_and_keep_to_the_policy() {
        let hub = TestHub::new(|c| c.lookup.max_card_bytes = 400);
        let smiths = hub.library("smiths").await;
        // Of another library: smiths, not used yet, may still correct its handle.
        let brothers = hub.library("brothers").await;
        let olga = hub.member(&brothers, "olga", 1).await;
        let (k1, s1) = keys(1, 1);
        let (_, other) = keys(1, 2);
        put_keys(&hub, &smiths, &k1, None).await;
        let bad = |answer: Answer| {
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.json());
            assert_eq!(answer.error(), "invalid_card");
        };
        bad(put_card(&hub, &smiths, signed(&card(&smiths, 1), &other)).await);
        let mut flipped = card(&smiths, 1).sign(&s1);
        flipped.data[5] ^= 1;
        bad(put_card(
            &hub,
            &smiths,
            serde_json::to_value(SignedJson::from(&flipped)).unwrap(),
        )
        .await);
        bad(put_card(
            &hub,
            &smiths,
            signed(
                &Card {
                    handle: "brothers".into(),
                    ..card(&smiths, 1)
                },
                &s1,
            ),
        )
        .await);
        bad(put_card(
            &hub,
            &smiths,
            signed(
                &Card {
                    library: olga.account.clone(),
                    ..card(&smiths, 1)
                },
                &s1,
            ),
        )
        .await);
        // S7: no contact window and no break on the card.
        bad(put_card(
            &hub,
            &smiths,
            signed(
                &Card {
                    window: Some(json!("19-23")),
                    ..card(&smiths, 1)
                },
                &s1,
            ),
        )
        .await);
        bad(put_card(
            &hub,
            &smiths,
            signed(
                &Card {
                    // `on_request` is accepted since V3 Phase 50; no automatic mode (S9).
                    mode: "automatic".into(),
                    ..card(&smiths, 1)
                },
                &s1,
            ),
        )
        .await);
        let large = Card {
            description: "x".repeat(400),
            ..card(&smiths, 1)
        };
        let answer = put_card(&hub, &smiths, signed(&large, &s1)).await;
        assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            found(&lookup(&hub, &olga, "smiths", None).await)
                .card
                .is_none()
        );

        // A changed handle drops the card (it names the handle).
        put_card(&hub, &smiths, signed(&card(&smiths, 1), &s1)).await;
        let answer = hub
            .post(
                "/api/library/handle",
                Some(&smiths.token),
                json!({ "handle": "smithies" }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let looked = found(&lookup(&hub, &olga, "smithies", None).await);
        assert!(looked.card.is_none() && looked.keys.is_some());
    }

    #[tokio::test]
    async fn the_operator_resets_lost_keys_and_readers_are_warned() {
        let hub = TestHub::open();
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let (k1, s1) = keys(1, 1);
        let (k2, s2) = keys(2, 2);
        put_keys(&hub, &smiths, &k1, None).await;
        let pin = judge(
            &found(&lookup(&hub, &olga, "smiths", None).await),
            "smiths@localhost:8743",
            HUB,
            None,
            T0,
        )
        .pin
        .unwrap();
        let change = KeyChange::sign(&s1, &k1, &k2, &binding(&smiths), T0);
        put_keys(&hub, &smiths, &k2, Some(&change)).await;

        let hub_ref = hub.state.hub();
        let id = hub_ref.libraries().unwrap()[0].id;
        assert_eq!(
            hub_ref.reset_library_keys(id, "lost computer", T0).unwrap(),
            Some(true)
        );
        assert_eq!(
            hub_ref.reset_library_keys(id, "again", T0).unwrap(),
            Some(false)
        );
        assert_eq!(
            hub_ref.reset_library_keys(id + 99, "none", T0).unwrap(),
            None
        );
        let state = hub.get("/api/library/keys", Some(&smiths.token)).await;
        assert_eq!(state.json()["keys"], Value::Null);
        assert_eq!(state.json()["floor"], 2);

        // A first set again, above every generation it had.
        let (k2x, s2x) = keys(2, 7);
        let answer = put_keys(&hub, &smiths, &k2x, None).await;
        assert_eq!(answer.error(), "key_change");
        let (k3x, s3x) = keys(3, 7);
        assert_eq!(
            put_keys(&hub, &smiths, &k3x, None).await.json()["put"],
            "first"
        );
        put_card(&hub, &smiths, signed(&card(&smiths, 3), &s3x)).await;
        let looked = found(&lookup(&hub, &olga, "smiths", Some(1)).await);
        let judged = judge(&looked, "smiths@localhost:8743", HUB, Some(&pin), T0);
        assert_eq!(judged.verdict, Verdict::Changed, "an unsigned change warns");
        let _ = (s2, s2x);

        let notices = hub_ref.notices(id).unwrap();
        assert_eq!(notices[0].kind, "keys_reset");
        assert_eq!(notices[0].reason, "lost computer");
        let log = hub_ref.log_entries(Some(id), 10).unwrap();
        assert_eq!(log[0].action, "reset-keys");
    }

    /// The reader's side of a request for a catalog (V3 Phase 50; in a browser by
    /// `.debug/TESTS/access_smoke.mjs`): what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_asks_for_a_catalog_as_a_personal_record() {
        let hub = TestHub::open();
        let text = async |name: &str| {
            String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
                .unwrap()
                .replace("\r\n", "\n")
        };
        let access = text("access.js").await;
        for part in [
            // Kept under the personal key before it is sent (a resend has the same id).
            r#"const KIND = "access";"#,
            "await keep(p, value);\n  try {\n    await send(p, value, keys, who, message);",
            // Sealed by the core to the keys the person accepted; the hub gets the
            // reply token's hash only.
            "wasm.sealAccessRequest(",
            "reply: c.base64url(wasm.tokenHash(value.reply_token))",
            // Without an answer of the library's hub the request is kept as it is (V3
            // Phase 59), and only a refusal forgets a new one.
            // An answer taken meanwhile is never overwritten or forgotten.
            "if (!await stillOpen(p, value)) {\n    return;",
            "if (e instanceof NotSent && await stillOpen(p, value)) {",
            r#"throw answer.error === "peer_unreachable" ? new NotKnown(message) : new NotSent(message);"#,
            r#"store.api("mailbox", store.json("POST", body), p.token)"#,
            r#"store.api("mailbox/withdraw""#,
            r#"store.api("tokens/revoke""#,
            // Answers and messages opened by the core; a replay changes nothing, an
            // unknown record is left alone.
            "wasm.openAccessAnswer(",
            "wasm.openAccessMessage(",
            "Number(message.n) <= Number(value.n || 0)",
            "The hub sees that you asked",
        ] {
            assert!(access.contains(part), "{part} missing in access.js");
        }
        assert!(!access.contains("innerHTML"), "text goes in as text only");
        let store = text("store.js").await;
        assert!(store.contains("if (remote.kind === INBOX_KIND) {"));
        let app = text("hub.js").await;
        assert!(app.contains("await access.absorb(p)"));
        let lookup = text("lookup.js").await;
        assert!(lookup.contains("access.panel(p, ui, library, keys"));
    }

    /// The reader's side of letters (V3 Phase 53; in a browser by
    /// `.debug/TESTS/mail_smoke.mjs`): what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_keeps_letters_as_personal_records_and_pins_keys() {
        let hub = TestHub::open();
        let text = async |name: &str| {
            String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
                .unwrap()
                .replace("\r\n", "\n")
        };
        let mail = text("mail.js").await;
        for part in [
            // The mail seed from the personal key's HMAC key, as the core makes it.
            r#"new TextEncoder().encode("shelfgauge mail seed v1")"#,
            r#"crypto.subtle.sign("HMAC", g.mac, SEED_LABEL)"#,
            r#"store.api("mail/key", store.json("PUT""#,
            // Opened by the core with the key in the hub's stamp, checked against the
            // pin first; a changed key holds the letters; the hub's time is kept.
            "wasm.openMail(seed, c.unbase64url(stamp.public), stamp.sender, me.id, stamp.letter, record.data, me.between)",
            "if (!knows(contact, stamp.public)) {",
            "holds = !(contact.keys || []).length;",
            "lookup.currentKeys(p, await libraryAddress(stamp.address))",
            "at: Number(stamp.at) || nowS(),",
            // Kept here before it is sent; the same id on a resend.
            "await store.write(p, LETTER, id, value);\n  return send(p, value);",
            "wasm.sealMail(seed, c.unbase64url(key.public), key.generation, me.id, value.with",
            // Another hub's people are kept by their network id (V3 Phase 59); its silence
            // says nothing about a library's keys, nor that a letter did not arrive.
            "sender: await elsewhere.key(hub, sender),",
            "e instanceof lookup.KeysNotTaken && !(e instanceof lookup.KeysNotNow)",
            r#"if (answer.error === "peer_unreachable" || (value.error === "peer_unreachable" && elsewhere.saysNothing(answer.error))) {"#,
            r#"store.api("mail", store.json("POST", body), p.token)"#,
            "The hub learns whom you allow and whom you block, never what you write.",
        ] {
            assert!(mail.contains(part), "{part} missing in mail.js");
        }
        assert!(!mail.contains("innerHTML"), "text goes in as text only");
        let store = text("store.js").await;
        assert!(store.contains("if (remote.kind === MAIL_KIND) {"));
        assert!(store.contains("r.kind === MAIL_KIND && r.stamp ? { stamp: r.stamp } : {}"));
        let app = text("hub.js").await;
        assert!(app.contains("await mail.absorb(p)"));
        assert!(app.contains("await mail.publishKey(p)"));
        // The page is served.
        assert_eq!(hub.get("/mail", None).await.status, StatusCode::OK);
    }

    /// The Mail page in the reader's layout (V3 Phase 53.2; in a browser by
    /// `.debug/TESTS/mail_smoke.mjs`): its own shell page with the reader's parts, kept
    /// by the Service Worker for offline use, and the star as a personal record.
    #[tokio::test]
    async fn the_mail_page_is_the_readers_layout_kept_offline() {
        let hub = TestHub::open();
        let page = hub.get("/mail", None).await;
        assert_eq!(page.status, StatusCode::OK);
        let html = String::from_utf8(page.body).unwrap();
        for part in [
            "/assets/reader.css",
            r#"class="icon-button sidebar-toggle""#,
            r#"<nav id="sidebar" class="sidebar mail-sidebar""#,
            r#"data-tab="direct">Direct</a>"#,
            r#"data-tab="saved">Saved</a>"#,
            r#"data-tab="groups">Groups</a>"#,
            r#"class="annotation-links mail-groups""#,
            r#"<div class="mail-members" hidden>"#,
            r##"aria-label="Mark read"><svg class="icon" aria-hidden="true"><use href="#i-mail-open">"##,
            r#"<symbol id="i-mail-open""#,
            r#"<button type="button" class="mail-jump">"#,
            r#"<symbol id="i-down""#,
            r#"class="icon-button list-members""#,
            r#"<div class="mail-known" hidden>"#,
            r#"class="icon-button list-write""#,
            // Delete is in the ⋯ menu, not beside Mark read.
            r##"<button type="button" class="list-delete"><svg class="icon" aria-hidden="true"><use href="#i-delete">"##,
            r#"class="icon-button list-remove""#,
            r#"class="list-rename" hidden"#,
            r#"class="list-leave" hidden"#,
            r#"<symbol id="i-people""#,
            r#"class="tab-panel" id="tab-find" data-tab="find""#,
            r#"class="list-actions" hidden"#,
            r#"<div class="tab-pager">"#,
            r#"data-page="-1" title="Page up""#,
            r#"data-page="1" title="Page down""#,
            r#"class="reader mail-column""#,
            r#"class="text" id="hub-app""#,
            r#"class="running-head""#,
            r#"class="status-unsent""#,
            r#"id="reader-settings""#,
            r#"class="icon-button mail-write""#,
            r#"<symbol id="i-send""#,
            r#"class="icon-button focus-button""#,
            r#"<symbol id="i-star""#,
        ] {
            assert!(html.contains(part), "{part} missing in /mail");
        }
        assert!(!html.contains("icon-button list-delete"));
        // Its text settings and focus mode are its own; the theme is shared (theme.js).
        assert!(html.contains(r#"data-local-settings data-own-settings="shelfgauge-mail-text">"#));
        // Other pages (the shelf) keep the shared ones.
        let home = String::from_utf8(hub.get("/", None).await.body).unwrap();
        assert!(home.contains("data-local-settings>") && !home.contains("data-own-settings"));
        let theme = String::from_utf8(hub.get("/assets/theme.js", None).await.body)
            .unwrap()
            .replace("\r\n", "\n");
        for part in [
            r#"const OWN_NAMES = ["font", "size", "leading", "width", "align", "status"];"#,
            "const OWN_KEY = root.dataset.ownSettings || \"\";",
            "const FOCUS = OWN_KEY ? `${OWN_KEY}-focus` : FOCUS_KEY;",
            "localStorage.setItem(OWN_KEY, JSON.stringify(own));",
        ] {
            assert!(theme.contains(part), "{part} missing in theme.js");
        }
        // reader.js is not loaded here: the mail logic stays out of it. No Reply in the
        // top bar: an open conversation has its reply line (mail.js).
        assert!(!html.contains("reader.js"));
        assert!(!html.contains("mail-reply-button"));
        // The Service Worker keeps it as a shell page of its own.
        let sw = String::from_utf8(hub.get("/sw.js", None).await.body).unwrap();
        assert!(sw.contains("const MAIL = `${BASE}/mail`;"));
        assert!(sw.contains("await cache.addAll([HOME, READER, MAIL, ...FILES]);"));
        assert!(sw.contains(r#"path === "/mail" ? MAIL : HOME"#));
        // The star: a personal record of its own kind, the newer choice winning.
        let mail = String::from_utf8(hub.get("/assets/mail.js", None).await.body)
            .unwrap()
            .replace("\r\n", "\n");
        for part in [
            r#"const STAR = "star";"#,
            "await store.write(p, STAR, id, { id, starred: Boolean(on), updated_at: nowS() });",
            "await store.remove(p, STAR, id);",
            // Letters opened once per page load, kept in memory.
            "const [list, known, starred] = await Promise.all([letters(p), contacts(p), stars(p)]);",
            // Groups (V3 Phase 53.1): a personal record per (id, starter); letters by
            // the members' passes, invites as ordinary letters; a list only from the
            // starter the device joined; a pass registered before joined is sent.
            r#"const GROUP = "group";"#,
            "new TextEncoder().encode(`${starter}:${id}`)",
            r#"store.api("mail/group", store.json("POST", {"#,
            r#"store.api(revoke ? "mail/pass/revoke" : "mail/pass","#,
            "const key = await groupKeyOf(field.id, sender);",
            "await pass(p, g);\n  g.state = \"joined\";",
            "return { fields: { with: g.key, group: g.key, mark, version, waiting: true } };",
            // The sidebar's toolbar as the reader's: groups can be checked and marked
            // read, the checked rows are lit, the pager is on every tab.
            "...itemCheckbox(conv.group.name), a);",
            r#"read.hidden = tab === "saved" || Boolean(people) || (tab === "direct" && !direct);"#,
            r#"classList.toggle("selected", box.checked)"#,
            // Mark read is on only with something unread among the checked.
            r#"boxes.some((box) => box.checked && box.closest("li").classList.contains("unread"))"#,
            "read.disabled = !fresh;",
            // Oldest first by default; the round button to the end scrolled towards; a
            // letter that comes while the end is in view is shown.
            r#"return localGet(ORDER_KEY) === "new";"#,
            r#"up === newestFirst() ? "To the newest letter" : "To the oldest letter""#,
            "if (!wanted().with || left <= window.innerHeight) {",
            "const follow = same && !newestFirst() && newest !== page.newest",
            r#"actions.hidden = boxes.length === 0 && !people && tab !== "direct";"#,
            // People on Direct: who had letters or a joined group with the account, not
            // everyone looked up; never the former holder of an address.
            "if (contact.account === me || !contact.address || contact.former) {",
            "if (contact.last_at) {",
            r#"if (g.state === "invited" || g.state === "declined") {"#,
            "return document.querySelector(\".mail-known\");",
            // Write to the people checked: never a library or someone blocked, at most
            // a group's number, a letter begun to others asked about first.
            r#"contact.kind === "library" || contact.hub || page.blocked.has(id) ? [] : itemCheckbox"#,
            "const tooMany = n > 1 && n + 1 > groupMembers();",
            r#"if (!beginLetter(rows.map((li) => li.dataset.address).join(", "))) {"#,
            // The members of a group in the sidebar: several removed by one new list,
            // all of them told; a letter begun to another is not readdressed silently;
            // a drawing keeps the rows checked.
            "x.members = x.members.filter((y) => !gone.includes(y));",
            "to: [...recipients(p, g), ...told].map((y) => y.account), invite_to: invited, extra: told,",
            "if (g.members.length - gone.length < 2) {",
            // Someone invited who has not joined has no pass: told by an ordinary letter.
            r#"const invited = gone.filter((m) => memberState(g, m.account) === "invited")"#,
            "&& !confirm(`You began a letter",
            // V3 Phase 56.12: measured before a group is made or changed; the list
            // goes to the others before the invites; the invites stop at the day's
            // limit and are kept one by one; a letter of a newer format is no junk.
            "  await checkList(p, g, clean);\n  await pass(p, g);",
            "const list = await writeGroup(p, g, \"\", { mark: MARK.list, to: before, quiet: true });",
            "if (LIMITS.includes(value.copies[m.account])) {",
            // A newer list kept meanwhile is never overwritten by a long send.
            "if (kept && kept.version >= g.version) {",
            r#"later = Boolean(e) && ["letter", "group", "text", "name", "attachments"].includes(e.message);"#,
            "sealedMailBytes(JSON.stringify(letter)) > max",
            "if (box && before.has(li.dataset.id)) {",
            "nodes = [el(\"h1\", { class: \"mail-with\" }, el(\"strong\", {}, g.name)), peopleLine(g)",
            // A tap on a row's padding checks it (the target on a touch screen).
            "padded.checked = !padded.checked;\n      syncTools();",
            "  setupPager();\n",
        ] {
            assert!(mail.contains(part), "{part} missing in mail.js");
        }
        assert!(!mail.contains("innerHTML"), "text goes in as text only");
    }

    /// The reader's side of the audience catalog (V3 Phase 51; in a browser by
    /// `.debug/TESTS/access_smoke.mjs`): what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_reads_another_librarys_catalog_with_its_read_token_alone() {
        let hub = TestHub::open();
        let text = async |name: &str| {
            String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
                .unwrap()
                .replace("\r\n", "\n")
        };
        let showcase = text("showcase.js").await;
        for part in [
            // The read token alone: no device token goes with the read, and a 401 is
            // the access's end, not this device's sign-out.
            // (beside it only the catalog index's `If-None-Match`, Phase A).
            "return store.readShared(other.hub, other.readToken, `audience/${path}`, headers);",
            "if (other && response.status === 401) {",
            // Checked against the pinned library and the audience scope, opened with
            // a generation the grant gave, at the paths under `a/`.
            "const owner = other ? other.id : account.library;",
            "header.key_scope !== (other ? c.AUDIENCE_SCOPE : c.LIBRARY_SCOPE)",
            "other.keys.find((k) => k.key_id === header.key_id)",
            "const place = (path) => (other ? `a/${path}` : path);",
            // Kept apart from the home library's catalog, forgotten when access ends.
            "return library ? `x/${library}/${path}` : path;",
            "export async function forgetOther(account, library) {",
            // No thumbnails asked for.
            "} else if (!other && response.status === 404 && ask",
        ] {
            assert!(showcase.contains(part), "{part} missing in showcase.js");
        }
        assert!(!showcase.contains("innerHTML"), "text goes in as text only");
        let access = text("access.js").await;
        for part in [
            r#"message.kind === "audience_key""#,
            "value.grant.audience = keys.slice(-MAX_AUDIENCE_KEYS);",
            "await forgetOther(p, value.library).catch(() => {});",
            "the hub also sees when your device fetches parts of its catalog",
        ] {
            assert!(access.contains(part), "{part} missing in access.js");
        }
        let crypto = text("crypto.js").await;
        assert!(crypto.contains(r#"[AUDIENCE_SCOPE]: "audience_catalog_key""#));
    }

    /// The reader's side of sharing books (V3 Phase 52; in a browser by
    /// `.debug/TESTS/share_smoke.mjs`): what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_asks_for_shared_books_and_reads_them_with_the_read_token() {
        let hub = TestHub::open();
        let text = async |name: &str| {
            String::from_utf8(hub.get(&format!("/assets/{name}"), None).await.body)
                .unwrap()
                .replace("\r\n", "\n")
        };
        let access = text("access.js").await;
        for part in [
            // Sealed to the library's keys as looked up again now, no reply token.
            "keys = await lookup.currentKeys(p, value.address);",
            "wasm.sealBookRequest(c.unbase64url(keys.seal), keys.generation, value.library, me.id,",
            r#"const body = Object.assign(recipient(value), { kind: "book_request", id: ask.request_id, data: c.base64url(sealed) });"#,
            // Answers matched by request, whatever their number.
            r#"if (message.kind === "receipt" || message.kind === "lent_book") {"#,
            "await takeBookMessage(p, value, message);",
            // A shared book never replaces the person's own library's copy.
            "if (!own || own.kind === store.LENT_KIND) {",
        ] {
            assert!(access.contains(part), "{part} missing in access.js");
        }
        let store = text("store.js").await;
        for part in [
            // The read token alone, its 401 the access's end, not a sign-out.
            "const response = lent === undefined ? await api(blobPath(id, path), {}, p.token) : await api(blobPath(id, path), lent ? { headers: { Authorization: `Bearer ${lent}` } } : {});",
            r#"return `${lentCopies.has(id) ? "lent" : "pub"}/${id}/${path}`;"#,
            "/\\/api\\/(?:pub|lent)\\/([0-9a-f]{32})\\//",
        ] {
            assert!(store.contains(part), "{part} missing in store.js");
        }
        let app = text("hub.js").await;
        for part in [
            "if (header.key_scope === c.AUDIENCE_SCOPE) {",
            "return { p, key: await c.aesKey(c.unbase64url(item.book_key)) };",
            // Never asked for again by itself.
            "if (item.kind === store.LENT_KIND) {",
        ] {
            assert!(app.contains(part), "{part} missing in hub.js");
        }
        let bookfile = text("bookfile.js").await;
        assert!(bookfile.contains("A book another library shares makes no book file"));
        let showcase = text("showcase.js").await;
        assert!(showcase.contains("await access.askBook(p, other.value, entry);"));
        assert!(showcase.contains("if (!store.isLent(publication)) {"));
        assert!(!showcase.contains("innerHTML"), "text goes in as text only");
        let sw = String::from_utf8(hub.get("/sw.js", None).await.body).unwrap();
        assert!(sw.contains("const BLOB = /^\\/api\\/(pub|lent)\\/[0-9a-f]{32}\\/"));
    }

    /// The reader's side (checked in a browser by `.debug/TESTS/address_smoke.mjs`):
    /// what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_looks_up_by_handle_and_pins_by_library() {
        let hub = TestHub::open();
        let lookup = String::from_utf8(hub.get("/assets/lookup.js", None).await.body)
            .unwrap()
            .replace("\r\n", "\n");
        for part in [
            // Only the handle goes to the hub, in a body; the pinned generation with it,
            // so a signed chain is followed.
            // The full address only for a library of another hub (V3 Phase 59).
            "const body = { address: parsed.hub ? parsed.full : parsed.handle };",
            "body.since = kept.value.generation;",
            r#"store.api("lookup", store.json("POST", lookupBody(parsed, kept)), p.token)"#,
            // The verdict is the core's; the pin is a personal record by library id.
            "wasm.judgeLookup(",
            "const id = await elsewhere.key(hub, pin.library);",
            r#"store.write(p, "pin", id, pin)"#,
            "Continue",
            "Cancel",
        ] {
            assert!(lookup.contains(part), "{part} missing in lookup.js");
        }
        assert!(
            !lookup.contains("innerHTML"),
            "hub text goes in as text only"
        );
        // Dates in English whatever the browser's language.
        assert!(lookup.contains(r#"new Intl.DateTimeFormat("en-GB""#));
        assert!(!lookup.contains("toLocaleDateString(undefined"));
        let app = String::from_utf8(hub.get("/assets/hub.js", None).await.body).unwrap();
        assert!(app.contains(r#"} else if (route === "/to") {"#));
        // Back after signing in only to a look-up page, never anywhere a link says.
        assert!(app.contains(r#"/^\/to(#[^\s]*)?$/.test(then)"#));
    }

    #[tokio::test]
    async fn the_to_page_is_one_static_page() {
        let hub = TestHub::open();
        let page = hub.get("/to", None).await;
        assert_eq!(page.status, StatusCode::OK);
        let home = hub.get("/", None).await;
        assert_eq!(page.body, home.body, "the fragment never reaches the hub");
    }
}

/// Libraries' mailboxes, the sender stamp, reply and read tokens, blocks (V3 Phase 49).
mod mailbox {
    use super::*;
    use sha2::{Digest, Sha256};
    use shelfgauge_core::card::KeySet;
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    use shelfgauge_core::mailbox::{ACCESS_REQUEST, Envelope, open, seal};

    const DAY: i64 = 86_400;

    fn id_bytes(hex: &str) -> [u8; 16] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    }

    /// The seal key of `generation` of a library whose keys come from `seed`.
    fn seal_key(seed: u8) -> SealKey {
        SealKey::from_seed([seed; 32])
    }

    /// Publishes a first key set of `generation` from `seed` for `lib`.
    async fn publish_keys(hub: &TestHub, lib: &Lib, generation: u32, seed: u8) {
        let set = KeySet::of(
            generation,
            &seal_key(seed),
            &MailKey::from_seed([seed; 32]),
            &SigningKey::from_seed([seed; 32]),
        );
        let answer = hub
            .send(
                Method::PUT,
                "/api/library/keys",
                Some(&lib.token),
                json!({ "keys": set }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // And a card that takes requests (V3 Phase 50), signed by these keys.
        publish_card(hub, lib, "on_request", generation, seed).await;
    }

    /// Publishes a card of `lib` in `mode`, signed by the key set of `generation`
    /// from `seed` (V3 Phase 50: only an `on_request` library takes requests).
    async fn publish_card(hub: &TestHub, lib: &Lib, mode: &str, generation: u32, seed: u8) {
        let card = shelfgauge_core::card::Card {
            at: T0,
            generation,
            handle: lib.handle.clone(),
            hub: "localhost:8743".into(),
            library: lib.id.clone(),
            mode: mode.into(),
            ..Default::default()
        };
        let signed = card.sign(&SigningKey::from_seed([seed; 32]));
        let body = serde_json::to_value(shelfgauge_core::card::SignedJson::from(&signed)).unwrap();
        let answer = hub
            .send(Method::PUT, "/api/library/card", Some(&lib.token), body)
            .await;
        assert!(answer.status.is_success(), "{}", answer.json());
    }

    /// A request's plaintext, 120 bytes (sealed: 174).
    fn note() -> Vec<u8> {
        let mut note = b"{\"note\":\"may I?\"}".to_vec();
        note.resize(120, b' ');
        note
    }

    /// An access request of `sender` to `lib`, sealed to its key from `seed` of
    /// `generation`.
    fn request(lib: &Lib, sender: &Device, id: &str, seed: u8, generation: u32) -> Vec<u8> {
        let (library, account) = (id_bytes(&lib.id), id_bytes(&sender.account));
        let envelope = Envelope {
            kind: ACCESS_REQUEST,
            library: &library,
            sender: &account,
            record_id: id,
            between_hubs: false,
        };
        seal(
            &seal_key(seed).public(),
            generation,
            &envelope,
            &note(),
            [7; 32],
        )
        .unwrap()
    }

    async fn write(
        hub: &TestHub,
        device: &Device,
        lib: &Lib,
        id: &str,
        data: &[u8],
        reply: Option<&str>,
    ) -> Answer {
        let mut body = json!({
            "library": lib.id, "kind": ACCESS_REQUEST, "id": id, "data": b64(data),
        });
        if let Some(token) = reply {
            body["reply"] = json!(b64(&Sha256::digest(token.as_bytes())));
        }
        hub.post("/api/mailbox", Some(&device.token), body).await
    }

    async fn pull(hub: &TestHub, lib: &Lib, since: i64) -> Value {
        let answer = hub
            .get(
                &format!("/api/library/mailbox?since={since}"),
                Some(&lib.token),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        answer.json()
    }

    fn refused(answer: &Answer, status: StatusCode, code: &str) {
        assert_eq!(
            (answer.status, answer.error().as_str()),
            (status, code),
            "{}",
            answer.json()
        );
    }

    /// Two libraries, `smiths` with keys of generation 1 (seed 1), and `olga` of
    /// `brothers`.
    async fn setup(hub: &TestHub) -> (Lib, Lib, Device) {
        let smiths = hub.library("smiths").await;
        let brothers = hub.library("brothers").await;
        publish_keys(hub, &smiths, 1, 1).await;
        let olga = hub.member(&brothers, "olga", 1).await;
        (smiths, brothers, olga)
    }

    #[tokio::test]
    async fn a_record_is_stamped_kept_once_and_opens_only_under_its_stamp() {
        let hub = TestHub::open();
        let (smiths, brothers, olga) = setup(&hub).await;
        let eve = hub.member(&brothers, "eve", 2).await;
        let before = hub.get("/api/library/pending", Some(&smiths.token)).await;
        assert_eq!(before.json()["mailbox"], 0);

        let data = request(&smiths, &olga, "r1", 1, 1);
        let first = write(&hub, &olga, &smiths, "r1", &data, None).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.json());
        assert_eq!(first.json()["seq"], 1);
        assert_eq!(first.json()["expires_at"], T0 + 30 * DAY);
        // A resend (a dropped answer) writes nothing twice.
        let again = write(&hub, &olga, &smiths, "r1", b"other bytes", None).await;
        assert_eq!(again.json(), first.json());
        // The body names no sender: the stamp is the token's.
        let mut forged = json!({
            "library": smiths.id, "kind": ACCESS_REQUEST, "id": "r2", "data": b64(&data),
        });
        forged["sender"] = json!(olga.account);
        let answer = hub.post("/api/mailbox", Some(&eve.token), forged).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        // Eve posts Olga's sealed bytes as her own: the hub cannot tell, the library
        // cannot open it.
        let copied = write(&hub, &eve, &smiths, "r1-copy", &data, None).await;
        assert_eq!(copied.status, StatusCode::OK);
        // Olga's id by another sender is refused.
        let squat = write(&hub, &eve, &smiths, "r1", &data, None).await;
        refused(&squat, StatusCode::CONFLICT, "record_id_used");

        let pending = hub.get("/api/library/pending", Some(&smiths.token)).await;
        assert_eq!(pending.json()["mailbox"], 2);
        assert_ne!(pending.json()["mark"], before.json()["mark"]);
        let pulled = pull(&hub, &smiths, 0).await;
        assert_eq!(pulled["seq"], 2);
        let records = pulled["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        let key = seal_key(1);
        let library = id_bytes(&smiths.id);
        let mut opened = Vec::new();
        for record in records {
            let sender = &record["sender"];
            assert_eq!(sender["library"], brothers.id);
            let account = id_bytes(sender["account"].as_str().unwrap());
            let envelope = Envelope {
                kind: record["kind"].as_str().unwrap(),
                library: &library,
                sender: &account,
                record_id: record["id"].as_str().unwrap(),
                between_hubs: false,
            };
            let sealed = URL_SAFE_NO_PAD
                .decode(record["data"].as_str().unwrap())
                .unwrap();
            opened.push((
                sender["address"].as_str().unwrap().to_owned(),
                open(&key, &envelope, &sealed).ok(),
            ));
        }
        assert_eq!(opened[0].0, "olga.brothers");
        assert_eq!(opened[0].1, Some(note()));
        assert_eq!(opened[1].0, "eve.brothers");
        assert_eq!(
            opened[1].1, None,
            "a copied record does not open under its stamp"
        );
        assert_eq!(pull(&hub, &smiths, 2).await["records"], json!([]));

        // The library deletes what it handled: a tombstone with a new number.
        let deleted = hub
            .post(
                "/api/library/mailbox/delete",
                Some(&smiths.token),
                json!({ "ids": ["r1-copy", "nothing"] }),
            )
            .await;
        assert_eq!(deleted.json()["deleted"], 1);
        let pulled = pull(&hub, &smiths, 2).await;
        assert_eq!(
            pulled["records"],
            json!([{ "id": "r1-copy", "kind": ACCESS_REQUEST, "seq": 3, "data": null,
                     "created_at": T0, "expires_at": T0 + 30 * DAY, "sender": null }])
        );
        // Only the library reads its mailbox, only devices write.
        let answer = hub.get("/api/library/mailbox", Some(&olga.token)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let by_library = write(&hub, &olga, &smiths, "r3", &data, None).await;
        refused(&by_library, StatusCode::CONFLICT, "request_open");
        let answer = hub
            .post(
                "/api/mailbox",
                Some(&brothers.token),
                json!({ "library": smiths.id, "kind": ACCESS_REQUEST, "id": "x", "data": b64(&data) }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_hub_refuses_what_a_mailbox_does_not_take() {
        let hub = TestHub::new(|c| {
            c.lending.max_mailbox_bytes = 300;
            c.lending.max_record_bytes = 256;
            c.lending.access_requests_per_day = 3;
        });
        let (smiths, brothers, olga) = setup(&hub).await;
        let unkeyed = hub.library("unkeyed").await;
        let data = request(&smiths, &olga, "r1", 1, 1);

        let own = hub.member(&smiths, "anna", 3).await;
        let answer = write(
            &hub,
            &own,
            &smiths,
            "r1",
            &request(&smiths, &own, "r1", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::BAD_REQUEST, "own_library");
        let answer = write(&hub, &olga, &unkeyed, "r1", &data, None).await;
        refused(&answer, StatusCode::CONFLICT, "no_keys");
        let stale = request(&smiths, &olga, "r1", 1, 2);
        let answer = write(&hub, &olga, &smiths, "r1", &stale, None).await;
        refused(&answer, StatusCode::CONFLICT, "stale_keys");
        let answer = write(&hub, &olga, &smiths, "r1", b"not sealed", None).await;
        refused(&answer, StatusCode::BAD_REQUEST, "bad_request");
        let answer = write(&hub, &olga, &smiths, "r1", &[1; 257], None).await;
        refused(&answer, StatusCode::PAYLOAD_TOO_LARGE, "too_large");
        let ghost = Lib {
            id: "00112233445566778899aabbccddeeff".into(),
            ..smiths.clone()
        };
        let answer = write(&hub, &olga, &ghost, "r1", &data, None).await;
        refused(&answer, StatusCode::NOT_FOUND, "no_such_address");
        let answer = hub
            .post(
                "/api/mailbox",
                Some(&olga.token),
                json!({ "library": smiths.id, "kind": "letter", "id": "r1", "data": b64(&data) }),
            )
            .await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "only access requests now"
        );

        // One open request per sender and library.
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r2",
            &request(&smiths, &olga, "r2", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::CONFLICT, "request_open");
        // The mailbox is full (300 bytes) for the next sender.
        let ivan = hub.member(&brothers, "ivan", 4).await;
        let answer = write(
            &hub,
            &ivan,
            &smiths,
            "i1",
            &request(&smiths, &ivan, "i1", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::PAYLOAD_TOO_LARGE, "mailbox_full");

        // Withdrawn, the request makes room; the library learns of it.
        let answer = hub
            .post(
                "/api/mailbox/withdraw",
                Some(&olga.token),
                json!({ "library": smiths.id, "id": "r1" }),
            )
            .await;
        assert_eq!(answer.json()["withdrawn"], true);
        let tombstone = &pull(&hub, &smiths, 0).await["records"][0];
        assert_eq!(
            (tombstone["id"].as_str(), tombstone["data"].is_null()),
            (Some("r1"), true)
        );
        let answer = write(
            &hub,
            &ivan,
            &smiths,
            "i1",
            &request(&smiths, &ivan, "i1", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // A withdrawn id is not written again.
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        refused(&answer, StatusCode::CONFLICT, "record_id_used");

        // A suspended library has no mailbox.
        let id = hub.state.hub().libraries().unwrap()[0].id;
        hub.state
            .hub()
            .set_library_suspended(id, true, "spam", hub.now())
            .unwrap();
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r9",
            &request(&smiths, &olga, "r9", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::NOT_FOUND, "no_such_address");
    }

    #[tokio::test]
    async fn new_requests_per_sender_and_day_are_limited() {
        let hub = TestHub::new(|c| c.lending.access_requests_per_day = 2);
        let (smiths, brothers, olga) = setup(&hub).await;
        let mut targets = vec![smiths];
        for handle in ["jones", "taylor"] {
            let lib = hub.library(handle).await;
            publish_keys(&hub, &lib, 1, 1).await;
            targets.push(lib);
        }
        for lib in &targets[..2] {
            let answer = write(&hub, &olga, lib, "r", &request(lib, &olga, "r", 1, 1), None).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        }
        // A resend is no new request, also after the day's are used up.
        let resend = write(&hub, &olga, &targets[0], "r", b"", None).await;
        assert_eq!(resend.status, StatusCode::OK);
        let third = &targets[2];
        let answer = write(
            &hub,
            &olga,
            third,
            "r",
            &request(third, &olga, "r", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        // Another sender has a day of its own.
        let ivan = hub.member(&brothers, "ivan", 4).await;
        let answer = write(
            &hub,
            &ivan,
            third,
            "r",
            &request(third, &ivan, "r", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_library_in_probation_writes_to_no_mailbox() {
        let hub = TestHub::new(|c| c.libraries.probation_days = 14);
        let (smiths, _brothers, olga) = setup(&hub).await;
        let data = request(&smiths, &olga, "r1", 1, 1);
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        refused(&answer, StatusCode::FORBIDDEN, "probation");
        hub.advance(15 * DAY);
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    }

    #[tokio::test]
    async fn only_a_library_on_request_takes_access_requests() {
        let hub = TestHub::new(|c| c.libraries.probation_days = 14);
        let brothers = hub.library("brothers").await;
        let olga = hub.member(&brothers, "olga", 1).await;
        let ivan = hub.member(&brothers, "ivan", 2).await;
        hub.advance(15 * DAY);
        // A library in probation counts as closed, whatever its card says.
        let smiths = hub.library("smiths").await;
        publish_keys(&hub, &smiths, 1, 1).await;
        let data = request(&smiths, &olga, "r1", 1, 1);
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        refused(&answer, StatusCode::FORBIDDEN, "closed");
        hub.advance(15 * DAY);
        // A closed card takes none.
        publish_card(&hub, &smiths, "closed", 1, 1).await;
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        refused(&answer, StatusCode::FORBIDDEN, "closed");
        publish_card(&hub, &smiths, "on_request", 1, 1).await;
        let answer = write(&hub, &olga, &smiths, "r1", &data, None).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // Closed again: a resend is answered, a new request is refused.
        publish_card(&hub, &smiths, "closed", 1, 1).await;
        let resend = write(&hub, &olga, &smiths, "r1", &data, None).await;
        assert_eq!(resend.json(), answer.json());
        let other = request(&smiths, &ivan, "i1", 1, 1);
        let answer = write(&hub, &ivan, &smiths, "i1", &other, None).await;
        refused(&answer, StatusCode::FORBIDDEN, "closed");
        // A library with keys and no card is closed.
        let taylor = hub.library("taylor").await;
        hub.advance(15 * DAY);
        let set = KeySet::of(
            1,
            &seal_key(1),
            &MailKey::from_seed([1; 32]),
            &SigningKey::from_seed([1; 32]),
        );
        let answer = hub
            .send(
                Method::PUT,
                "/api/library/keys",
                Some(&taylor.token),
                json!({ "keys": set }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK);
        let to_taylor = request(&taylor, &ivan, "t1", 1, 1);
        let answer = write(&hub, &ivan, &taylor, "t1", &to_taylor, None).await;
        refused(&answer, StatusCode::FORBIDDEN, "closed");
    }

    #[tokio::test]
    async fn a_library_lists_keeps_and_releases_the_tokens_given_to_it() {
        let hub = TestHub::new(|c| {
            c.lending.grant_reply_days = 100;
            // Unused libraries stay (they are deleted by the same sweep).
            c.libraries.unused_library_days = 0;
        });
        let (smiths, brothers, olga) = setup(&hub).await;
        let ivan = hub.member(&brothers, "ivan", 2).await;
        let jones = hub.library("jones").await;
        publish_keys(&hub, &jones, 1, 1).await;
        let (olgas, ivans, olgas_jones) = ("o".repeat(43), "i".repeat(43), "j".repeat(43));
        let hash = |t: &str| b64(&Sha256::digest(t.as_bytes()));
        for (device, lib, id, token) in [
            (&olga, &smiths, "r1", &olgas),
            (&ivan, &smiths, "i1", &ivans),
            (&olga, &jones, "r1", &olgas_jones),
        ] {
            let data = request(lib, device, id, 1, 1);
            let answer = write(&hub, device, lib, id, &data, Some(token)).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        }
        let listed = hub
            .get("/api/library/reply-tokens", Some(&smiths.token))
            .await;
        assert_eq!(listed.status, StatusCode::OK);
        let mut hashes: Vec<String> = (listed.json()["tokens"].as_array().unwrap().iter())
            .map(|t| {
                assert_eq!(t["expires_at"], T0 + 30 * DAY);
                t["hash"].as_str().unwrap().to_owned()
            })
            .collect();
        hashes.sort();
        let mut expected = vec![hash(&olgas), hash(&ivans)];
        expected.sort();
        assert_eq!(hashes, expected, "only the tokens given to this library");

        // Kept: the grant's life from now; another library's token is not kept.
        hub.advance(DAY);
        let kept = hub
            .post(
                "/api/library/reply-tokens/keep",
                Some(&smiths.token),
                json!({ "hashes": [hash(&olgas), hash(&olgas_jones)] }),
            )
            .await;
        assert_eq!(
            kept.json()["tokens"],
            json!([{ "hash": hash(&olgas), "expires_at": T0 + DAY + 100 * DAY }])
        );
        let kept = hub
            .post(
                "/api/library/reply-tokens/keep",
                Some(&jones.token),
                json!({ "hashes": [hash(&olgas_jones)] }),
            )
            .await;
        assert_eq!(kept.json()["tokens"].as_array().unwrap().len(), 1);
        // The request's own life ends; the kept token still writes.
        hub.advance(40 * DAY);
        hub.state.hub().expire(hub.now()).unwrap();
        let answer = reply(&hub, &olgas, "a1", b"answer").await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let answer = reply(&hub, &ivans, "a1", b"answer").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        // Released, it writes nothing; Jones's token is not Smiths's to release.
        let released = hub
            .post(
                "/api/library/reply-tokens/release",
                Some(&smiths.token),
                json!({ "hashes": [hash(&olgas), hash(&olgas_jones)] }),
            )
            .await;
        assert_eq!(released.json()["released"], 1);
        let answer = reply(&hub, &olgas, "a2", b"answer").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        let answer = reply(&hub, &olgas_jones, "a1", b"answer").await;
        assert_eq!(answer.status, StatusCode::OK);
        // What it wrote stays in Olga's account.
        assert_eq!(inbox(&hub, &olga).await.len(), 2);
        // Devices do not use these routes.
        let answer = hub
            .get("/api/library/reply-tokens", Some(&olga.token))
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_library_lists_its_read_tokens_and_a_deleted_one_is_gone_at_once() {
        let hub = TestHub::open();
        let (smiths, _brothers, _olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        let (a, b) = (b64(&[1; 32]), b64(&[2; 32]));
        for (lib, hash) in [(&smiths, &a), (&smiths, &b)] {
            let answer = hub
                .send(
                    Method::PUT,
                    &format!("/api/library/read-tokens/{hash}"),
                    Some(&lib.token),
                    json!({}),
                )
                .await;
            assert!(answer.status.is_success(), "{}", answer.json());
        }
        let listed = hub
            .get("/api/library/read-tokens", Some(&smiths.token))
            .await;
        assert_eq!(listed.json()["hashes"], json!([a, b]));
        let listed = hub
            .get("/api/library/read-tokens", Some(&jones.token))
            .await;
        assert_eq!(listed.json()["hashes"], json!([]));
        let answer = hub
            .send(
                Method::DELETE,
                &format!("/api/library/read-tokens/{a}"),
                Some(&smiths.token),
                json!({}),
            )
            .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let listed = hub
            .get("/api/library/read-tokens", Some(&smiths.token))
            .await;
        assert_eq!(listed.json()["hashes"], json!([b]));
    }

    /// Phase A, decision 10: catalog reads are conditional. The `ETag` changes with
    /// every write; a read naming it gets `304` without a body; an `ETag` of another
    /// library's blob (or of the members' catalog) never matches; thumbnails may be
    /// kept a day.
    #[tokio::test]
    async fn catalog_reads_answer_not_modified_for_the_etag_they_name() {
        let hub = TestHub::open();
        let (smiths, _, olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        let ann = hub.member(&smiths, "ann", 3).await;
        let thumbnail = format!("t/{}", "ab".repeat(16));
        for (lib, path) in [
            (&smiths, "index"),
            (&smiths, "a/index"),
            (&jones, "index"),
            (&smiths, thumbnail.as_str()),
        ] {
            let put = hub
                .put(
                    &format!("/api/catalog/{path}"),
                    &lib.token,
                    catalog_blob(100, 1),
                )
                .await;
            assert!(put.status.is_success(), "{path}");
        }
        add_read_token(&hub, &smiths, "olga-reads-smiths").await;
        let read = async |uri: &str, token: &str, etag: Option<&str>| {
            hub.call_with(
                Method::GET,
                uri,
                Some(token),
                Body::empty(),
                |r| match etag {
                    Some(etag) => r.header(header::IF_NONE_MATCH, etag),
                    None => r,
                },
            )
            .await
        };
        for (uri, token) in [
            ("/api/catalog/index", ann.token.as_str()),
            ("/api/audience/index", "olga-reads-smiths"),
        ] {
            let first = read(uri, token, None).await;
            assert_eq!(first.status, StatusCode::OK, "{uri}");
            assert_eq!(first.headers[header::CACHE_CONTROL], "private, no-cache");
            let etag = first.headers[header::ETAG].to_str().unwrap().to_owned();
            assert!(etag.starts_with('"') && etag.len() == 34, "{etag}");
            let same = read(uri, token, Some(&etag)).await;
            assert_eq!(same.status, StatusCode::NOT_MODIFIED, "{uri}");
            assert!(same.body.is_empty());
            assert_eq!(same.headers[header::ETAG], etag.as_str());
            let listed = read(uri, token, Some(&format!("\"x\", W/{etag}"))).await;
            assert_eq!(listed.status, StatusCode::NOT_MODIFIED, "a list, weak");
            // Another library's index, and the other catalog of this one, never match.
            let jones_etag = read("/api/catalog/index", &jones.token, None).await.headers
                [header::ETAG]
                .to_str()
                .unwrap()
                .to_owned();
            let other = read(uri, token, Some(&jones_etag)).await;
            assert_eq!(other.status, StatusCode::OK);
            assert_eq!(other.body, catalog_blob(100, 1));
        }
        let members = read("/api/catalog/index", &ann.token, None).await.headers[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let audience = read("/api/audience/index", "olga-reads-smiths", Some(&members)).await;
        assert_eq!(audience.status, StatusCode::OK);
        // A new write: a new ETag, the old one no longer matches.
        let put = hub
            .put("/api/catalog/index", &smiths.token, catalog_blob(100, 1))
            .await;
        assert_eq!(put.status, StatusCode::NO_CONTENT);
        let changed = read("/api/catalog/index", &ann.token, Some(&members)).await;
        assert_eq!(changed.status, StatusCode::OK);
        assert_ne!(changed.headers[header::ETAG], members.as_str());
        // A thumbnail may be kept a day.
        let cover = read(&format!("/api/catalog/{thumbnail}"), &ann.token, None).await;
        assert_eq!(
            cover.headers[header::CACHE_CONTROL],
            "private, max-age=86400"
        );
        let _ = olga;
        // The reader keeps the sealed index with its ETag and names it, for both
        // catalogs (`fetchBlob` goes to `/api/catalog` or `/api/audience`).
        let showcase = String::from_utf8(hub.get("/assets/showcase.js", None).await.body).unwrap();
        for part in [
            r#"{ "If-None-Match": kept.etag }"#,
            "const unchanged = response.status === 304 && Boolean(conditional);",
            "const blob = unchanged ? kept.sealed : new Uint8Array(await response.arrayBuffer());",
            "plain, sealed: blob, etag, kept_at: keptAt,",
        ] {
            assert!(showcase.contains(part), "{part} missing in showcase.js");
        }
    }

    /// Reads from other hubs (V3 Phase 59; in a browser by
    /// `.debug/TESTS/multihub_smoke.mjs`): what must never change unnoticed.
    #[tokio::test]
    async fn the_reader_reads_from_other_hubs_with_the_read_token_alone() {
        let hub = TestHub::open();
        let text = async |uri: &str| {
            String::from_utf8(hub.get(uri, None).await.body)
                .unwrap()
                .replace("\r\n", "\n")
        };
        let store = text("/assets/store.js").await;
        for part in [
            // The read token alone, nothing of this hub's.
            "headers: Object.assign({ Authorization: `Bearer ${token}` }, headers),",
            r#"credentials: hub ? "omit" : "same-origin","#,
            // Only the hubs this page was given, which this hub names for the account.
            "from = originOf(hub, (document.body.dataset.reads || \"\").split(\" \"));",
            "const origins = (await response.json()).reads_from || [];",
            // The list goes with the account.
            "await (await caches.open(READS)).delete(readsKey(p))",
        ] {
            assert!(store.contains(part), "{part} missing in store.js");
        }
        // The Service Worker puts them into the policy of the pages, origins only.
        let sw = text("/sw.js").await;
        for part in [
            r"const ORIGIN = /^https?:\/\/[a-z0-9.-]+(:[0-9]{1,5})?$/;",
            "(kept.origins || []).filter((o) => ORIGIN.test(o))",
            "`connect-src 'self' ${origins}`",
            r#"replace("<body ", `<body data-reads="${origins}" `)"#,
        ] {
            assert!(sw.contains(part), "{part} missing in sw.js");
        }
        // What it replaces is there; the page itself names no other hub to anyone.
        let page = hub.get("/", None).await;
        let policy = page.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(policy.contains("connect-src 'self';"), "{policy}");
        let html = String::from_utf8(page.body).unwrap();
        assert!(html.contains("<body ") && !html.contains("data-reads"));
    }

    /// Registers the read token `bearer` for `lib`.
    async fn add_read_token(hub: &TestHub, lib: &Lib, bearer: &str) {
        let hash = b64(&Sha256::digest(bearer.as_bytes()));
        let answer = hub
            .send(
                Method::PUT,
                &format!("/api/library/read-tokens/{hash}"),
                Some(&lib.token),
                json!({}),
            )
            .await;
        assert!(answer.status.is_success(), "{}", answer.json());
    }

    #[tokio::test]
    async fn a_read_token_reads_its_librarys_audience_catalog_only() {
        let hub = TestHub::open();
        let (smiths, brothers, olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        let ann = hub.member(&smiths, "ann", 3).await;
        for (lib, path, fill) in [
            (&smiths, "a/index", 1),
            (&smiths, "a/c/0", 2),
            (&smiths, "index", 3),
            (&jones, "a/index", 4),
        ] {
            let put = hub
                .put(
                    &format!("/api/catalog/{path}"),
                    &lib.token,
                    catalog_blob(64, fill),
                )
                .await;
            assert_eq!(put.status, StatusCode::CREATED, "{path}");
        }
        let listed = hub.get("/api/catalog", Some(&smiths.token)).await.json();
        let paths: Vec<&str> = listed["blobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["a/c/0", "a/index", "index"]);
        add_read_token(&hub, &smiths, "olga-reads-smiths").await;

        // The read token reads `a/` of its own library, without a device token.
        let read = hub
            .get("/api/audience/index", Some("olga-reads-smiths"))
            .await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(read.body, catalog_blob(64, 1));
        assert_eq!(read.headers[header::CACHE_CONTROL], "private, no-cache");
        let chunk = hub
            .get("/api/audience/c/0", Some("olga-reads-smiths"))
            .await;
        assert_eq!(chunk.body, catalog_blob(64, 2));
        // Never the members' catalog, nor a path that is none.
        for path in ["a/index", "c/1", "nothing", "../index"] {
            let answer = hub
                .get(&format!("/api/audience/{path}"), Some("olga-reads-smiths"))
                .await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        }
        // A device token, the library's token or an unknown one are no read token.
        for token in [olga.token.as_str(), smiths.token.as_str(), "guess", ""] {
            let answer = hub.get("/api/audience/index", Some(token)).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{token}");
        }
        assert_eq!(
            hub.get("/api/audience/index", None).await.status,
            StatusCode::UNAUTHORIZED
        );
        // A member's device reads the Showcase, not the audience catalog (strict for
        // now); the library itself reads both.
        assert_eq!(
            hub.get("/api/catalog/a/index", Some(&ann.token))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            hub.get("/api/catalog/index", Some(&ann.token)).await.status,
            StatusCode::OK
        );
        assert_eq!(
            hub.get("/api/catalog/a/index", Some(&smiths.token))
                .await
                .body,
            catalog_blob(64, 1)
        );
        // Another library's devices write no audience blob.
        assert_eq!(
            hub.put("/api/catalog/a/c/1", &olga.token, catalog_blob(10, 9))
                .await
                .status,
            StatusCode::FORBIDDEN
        );
        let _ = brothers;

        // A suspended lending library: refused, and back after.
        let id = hub
            .state
            .hub()
            .libraries()
            .unwrap()
            .into_iter()
            .map(|l| l.id)
            .min()
            .unwrap(); // smiths, made first
        hub.state
            .hub()
            .set_library_suspended(id, true, "x", hub.now())
            .unwrap();
        let answer = hub
            .get("/api/audience/index", Some("olga-reads-smiths"))
            .await;
        assert_eq!(
            (answer.status, answer.error().as_str()),
            (StatusCode::FORBIDDEN, "suspended")
        );
        hub.state
            .hub()
            .set_library_suspended(id, false, "cleared", hub.now())
            .unwrap();
        assert_eq!(
            hub.get("/api/audience/index", Some("olga-reads-smiths"))
                .await
                .status,
            StatusCode::OK
        );

        // Remove access deletes the read token: refused at once.
        let hash = b64(&Sha256::digest(b"olga-reads-smiths"));
        hub.send(
            Method::DELETE,
            &format!("/api/library/read-tokens/{hash}"),
            Some(&smiths.token),
            json!({}),
        )
        .await;
        assert_eq!(
            hub.get("/api/audience/index", Some("olga-reads-smiths"))
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );
    }

    /// A book request (V3 Phase 52) of `sender` to `lib` (keys from `seed`, generation
    /// 1), as the hub sees it: sealed under the `book_request` label.
    async fn write_book(hub: &TestHub, device: &Device, lib: &Lib, id: &str, seed: u8) -> Answer {
        let (library, account) = (id_bytes(&lib.id), id_bytes(&device.account));
        let envelope = Envelope {
            kind: shelfgauge_core::mailbox::BOOK_REQUEST,
            library: &library,
            sender: &account,
            record_id: id,
            between_hubs: false,
        };
        let data = seal(&seal_key(seed).public(), 1, &envelope, &note(), [7; 32]).unwrap();
        let body = json!({
            "library": lib.id, "kind": "book_request", "id": id, "data": b64(&data),
        });
        hub.post("/api/mailbox", Some(&device.token), body).await
    }

    /// A manifest blob whose plaintext header names `scope`.
    fn manifest(scope: &str, fill: u8) -> Vec<u8> {
        let header = shelfgauge_core::publication::KeyHeader {
            library: "ab".repeat(16),
            key_scope: scope.into(),
            key_owner: "ab".repeat(16),
            key_id: 1,
            book_key: "c2VhbGVk".into(),
        }
        .encode();
        let mut data = vec![0, 2];
        data.extend_from_slice(&(header.len() as u16).to_be_bytes());
        data.extend_from_slice(&header);
        data.extend_from_slice(&[7; 12]);
        data.extend(std::iter::repeat_n(fill, 32));
        data
    }

    #[tokio::test]
    async fn nothing_is_shared_while_the_hub_does_not_share() {
        let hub = TestHub::open();
        let (smiths, _brothers, olga) = setup(&hub).await;
        let info = hub.get("/api/info", None).await.json();
        assert_eq!(info["lending"]["outsiders"], false);
        assert_eq!(info["lending"]["book_requests_per_day"], 3);
        assert_eq!(info["lending"]["max_lent_copy_days"], 3);
        refused(
            &write_book(&hub, &olga, &smiths, "b1", 1).await,
            StatusCode::FORBIDDEN,
            "sharing_off",
        );
        let id = pub_id(1);
        refused(
            &hub.put(
                &format!("/api/pub/{id}/p/0?share=3"),
                &smiths.token,
                blob(40, 1),
            )
            .await,
            StatusCode::FORBIDDEN,
            "sharing_off",
        );
        add_read_token(&hub, &smiths, "olga-reads-smiths").await;
        refused(
            &hub.get(
                &format!("/api/lent/{id}/manifest"),
                Some("olga-reads-smiths"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "sharing_off",
        );
        // Access requests go on as before.
        let data = request(&smiths, &olga, "r1", 1, 1);
        assert_eq!(
            write(&hub, &olga, &smiths, "r1", &data, None).await.status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn book_requests_are_limited_per_sender_library_and_day() {
        let hub = TestHub::new(|c| {
            c.lending.outsiders = true;
            c.lending.book_requests_per_day = 2;
        });
        let (smiths, brothers, olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        publish_keys(&hub, &jones, 1, 4).await;
        let eve = hub.member(&brothers, "eve", 2).await;
        let first = write_book(&hub, &olga, &smiths, "b1", 1).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.json());
        assert_eq!(first.json()["expires_at"], T0 + 7 * DAY);
        // A resend is no new request.
        assert_eq!(
            write_book(&hub, &olga, &smiths, "b1", 1).await.json(),
            first.json()
        );
        hub.advance(60);
        assert_eq!(
            write_book(&hub, &olga, &smiths, "b2", 1).await.status,
            StatusCode::OK
        );
        let third = write_book(&hub, &olga, &smiths, "b3", 1).await;
        refused(&third, StatusCode::TOO_MANY_REQUESTS, "book_limit");
        assert_eq!(third.headers[header::RETRY_AFTER], (DAY - 60).to_string());
        // A limit like the others: the operator sees it (V3 Phase 56).
        assert_eq!(hub.state.counters().refused_today["book_limit"], 1);
        hub.state.write_status().unwrap();
        let today = hub.state.hub().status_today(hub.now()).unwrap();
        assert_eq!(today.members_refused["book_limit"], 1);
        assert!(today.refused.is_empty(), "{today:?}");
        // Counted per library and per sender.
        assert_eq!(
            write_book(&hub, &olga, &jones, "b4", 4).await.status,
            StatusCode::OK
        );
        assert_eq!(
            write_book(&hub, &eve, &smiths, "b5", 1).await.status,
            StatusCode::OK
        );
        // A book request carries no reply token.
        let (library, account) = (id_bytes(&smiths.id), id_bytes(&eve.account));
        let envelope = Envelope {
            kind: shelfgauge_core::mailbox::BOOK_REQUEST,
            library: &library,
            sender: &account,
            record_id: "b6",
            between_hubs: false,
        };
        let data = seal(&seal_key(1).public(), 1, &envelope, &note(), [7; 32]).unwrap();
        let with_reply = hub
            .post(
                "/api/mailbox",
                Some(&eve.token),
                json!({
                    "library": smiths.id, "kind": "book_request", "id": "b6",
                    "data": b64(&data), "reply": b64(&[1; 32]),
                }),
            )
            .await;
        assert_eq!(with_reply.status, StatusCode::BAD_REQUEST);

        // Handled (deleted by the library), they still count for the day.
        let deleted = hub
            .post(
                "/api/library/mailbox/delete",
                Some(&smiths.token),
                json!({ "ids": ["b1", "b2"] }),
            )
            .await;
        assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.json());
        refused(
            &write_book(&hub, &olga, &smiths, "b7", 1).await,
            StatusCode::TOO_MANY_REQUESTS,
            "book_limit",
        );
        // A day later the first went out of the window.
        hub.advance(DAY - 60);
        assert_eq!(
            write_book(&hub, &olga, &smiths, "b7", 1).await.status,
            StatusCode::OK
        );
        // Open (unanswered) requests also count: the library is offline for days.
        hub.advance(2 * DAY);
        assert_eq!(
            write_book(&hub, &olga, &smiths, "b8", 1).await.status,
            StatusCode::OK
        );
        hub.advance(2 * DAY);
        refused(
            &write_book(&hub, &olga, &smiths, "b9", 1).await,
            StatusCode::CONFLICT,
            "request_open",
        );
        // A blocked sender is refused as for access requests.
        let blocked = hub
            .send(
                Method::PUT,
                &format!("/api/library/blocks/{}", eve.account),
                Some(&smiths.token),
                json!({}),
            )
            .await;
        assert!(blocked.status.is_success(), "{}", blocked.json());
        hub.advance(2 * DAY);
        refused(
            &write_book(&hub, &eve, &smiths, "b10", 1).await,
            StatusCode::FORBIDDEN,
            "blocked",
        );
    }

    #[tokio::test]
    async fn a_shared_copy_is_read_by_read_tokens_only_and_goes_at_its_time() {
        let hub = TestHub::new(|c| {
            c.lending.outsiders = true;
            c.limits.publication_expiry_days = 0;
        });
        let (smiths, _brothers, olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        let ann = hub.member(&smiths, "ann", 3).await;
        let (shared, members) = (pub_id(1), pub_id(2));
        // Asked for 5 days, kept for the hub's 3.
        let part = hub
            .put(
                &format!("/api/pub/{shared}/p/0?share=5"),
                &smiths.token,
                blob(40, 1),
            )
            .await;
        assert_eq!(part.status, StatusCode::CREATED, "{}", part.json());
        // Its manifest must name the audience scope, a members' one must not.
        assert_eq!(
            hub.put(
                &format!("/api/pub/{shared}/manifest?share=5"),
                &smiths.token,
                manifest("library", 2)
            )
            .await
            .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            hub.put(
                &format!("/api/pub/{shared}/manifest?share=5"),
                &smiths.token,
                manifest("audience", 2)
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            hub.put(
                &format!("/api/pub/{members}/manifest"),
                &smiths.token,
                manifest("audience", 3)
            )
            .await
            .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            hub.put(
                &format!("/api/pub/{members}/manifest"),
                &smiths.token,
                manifest("library", 3)
            )
            .await
            .status,
            StatusCode::CREATED
        );
        // One publication never changes its scope.
        assert_eq!(
            hub.put(
                &format!("/api/pub/{members}/p/0?share=3"),
                &smiths.token,
                blob(40, 4)
            )
            .await
            .status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            hub.put(
                &format!("/api/pub/{shared}/p/1"),
                &smiths.token,
                blob(40, 4)
            )
            .await
            .status,
            StatusCode::BAD_REQUEST
        );
        let listed = hub.get("/api/pub", Some(&smiths.token)).await.json();
        let list = listed["publications"].as_array().unwrap();
        assert_eq!(list[0]["shared"], true);
        assert_eq!(list[0]["expires_at"], T0 + 3 * DAY);
        assert_eq!(list[1]["shared"], false);
        assert_eq!(list[1]["expires_at"], Value::Null);

        add_read_token(&hub, &smiths, "olga-reads-smiths").await;
        add_read_token(&hub, &jones, "olga-reads-jones").await;
        let read = hub
            .get(
                &format!("/api/lent/{shared}/manifest"),
                Some("olga-reads-smiths"),
            )
            .await;
        assert_eq!(read.status, StatusCode::OK);
        assert_eq!(read.body, manifest("audience", 2));
        assert_eq!(read.headers[header::CACHE_CONTROL], "private, no-store");
        assert_eq!(
            hub.get(
                &format!("/api/lent/{shared}/p/0"),
                Some("olga-reads-smiths")
            )
            .await
            .body,
            blob(40, 1)
        );
        // Never the members' copy, another library's token, a blob that is none.
        for (path, token) in [
            (format!("{members}/manifest"), "olga-reads-smiths"),
            (format!("{shared}/manifest"), "olga-reads-jones"),
            (format!("{shared}/p/7"), "olga-reads-smiths"),
            (format!("{shared}/nothing"), "olga-reads-smiths"),
        ] {
            let answer = hub.get(&format!("/api/lent/{path}"), Some(token)).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        }
        // A device or library token is no read token there.
        for token in [olga.token.as_str(), smiths.token.as_str(), "guess"] {
            let answer = hub
                .get(&format!("/api/lent/{shared}/manifest"), Some(token))
                .await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        }
        // The library's members read their own copies, not the shared one; the
        // library reads both.
        assert_eq!(
            hub.get(&format!("/api/pub/{shared}/manifest"), Some(&ann.token))
                .await
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            hub.get(&format!("/api/pub/{members}/manifest"), Some(&ann.token))
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            hub.get(&format!("/api/pub/{shared}/manifest"), Some(&smiths.token))
                .await
                .status,
            StatusCode::OK
        );
        // Counted for the library's day (written with the status row).
        hub.state.write_status().unwrap();
        let state = hub.get("/api/library/state", Some(&smiths.token)).await;
        let today = &state.json()["today"];
        assert_eq!(today["copies_shared"], 1);
        assert_eq!(today["shared_reads"], 2);

        // Read every day, it still goes at its time (and the members' copy stays:
        // this hub keeps those for ever).
        hub.advance(3 * DAY - 1);
        assert_eq!(
            hub.get(
                &format!("/api/lent/{shared}/p/0"),
                Some("olga-reads-smiths")
            )
            .await
            .status,
            StatusCode::OK
        );
        assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 0);
        hub.advance(1);
        assert_eq!(
            hub.get(
                &format!("/api/lent/{shared}/p/0"),
                Some("olga-reads-smiths")
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            hub.put(
                &format!("/api/pub/{shared}/p/1?share=3"),
                &smiths.token,
                blob(40, 5)
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(hub.state.hub().expire(hub.now()).unwrap().0, 1);
        let listed = hub.get("/api/pub", Some(&smiths.token)).await.json();
        assert_eq!(listed["publications"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_shared_copy_taken_down_is_gone_and_reads_are_limited() {
        let hub = TestHub::new(|c| {
            c.lending.outsiders = true;
            c.lending.book_reads_per_minute = 2;
        });
        let (smiths, _brothers, _olga) = setup(&hub).await;
        let id = pub_id(1);
        hub.put(
            &format!("/api/pub/{id}/manifest?share=3"),
            &smiths.token,
            manifest("audience", 1),
        )
        .await;
        add_read_token(&hub, &smiths, "first").await;
        add_read_token(&hub, &smiths, "second").await;
        let uri = format!("/api/lent/{id}/manifest");
        for _ in 0..2 {
            assert_eq!(hub.get(&uri, Some("first")).await.status, StatusCode::OK);
        }
        refused(
            &hub.get(&uri, Some("first")).await,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        );
        assert_eq!(hub.get(&uri, Some("second")).await.status, StatusCode::OK);
        let taken: PublicationId = id.parse().unwrap();
        assert!(
            hub.state
                .hub()
                .takedown_by_operator(&taken, "a notice", hub.now())
                .unwrap()
                .is_some()
        );
        refused(
            &hub.get(&uri, Some("second")).await,
            StatusCode::GONE,
            "taken_down",
        );
        // Turned off on a running hub: what is still there is not served.
        let other = pub_id(2);
        assert_eq!(
            hub.put(
                &format!("/api/pub/{other}/manifest?share=3"),
                &smiths.token,
                manifest("audience", 1),
            )
            .await
            .status,
            StatusCode::CREATED
        );
        std::fs::write(
            hub.dir.path().join("hub.toml"),
            "[libraries]\nregistration = \"open\"\n[lending]\noutsiders = false\n",
        )
        .unwrap();
        hub.state.reload().unwrap();
        refused(
            &hub.get(&format!("/api/lent/{other}/manifest"), Some("second"))
                .await,
            StatusCode::FORBIDDEN,
            "sharing_off",
        );
    }

    #[tokio::test]
    async fn audience_reads_are_limited_per_read_token() {
        let hub = TestHub::new(|c| c.lending.reads_per_minute = 2);
        let (smiths, _brothers, _olga) = setup(&hub).await;
        hub.put("/api/catalog/a/index", &smiths.token, catalog_blob(64, 1))
            .await;
        add_read_token(&hub, &smiths, "first").await;
        add_read_token(&hub, &smiths, "second").await;
        for _ in 0..2 {
            assert_eq!(
                hub.get("/api/audience/index", Some("first")).await.status,
                StatusCode::OK
            );
        }
        let answer = hub.get("/api/audience/index", Some("first")).await;
        assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            hub.get("/api/audience/index", Some("second")).await.status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn expired_records_are_left_out_and_swept() {
        // Unused libraries stay (they are deleted by the same sweep).
        let hub = TestHub::new(|c| c.libraries.unused_library_days = 0);
        let (smiths, _brothers, olga) = setup(&hub).await;
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r1",
            &request(&smiths, &olga, "r1", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        let bytes = hub.state.hub().total_bytes().unwrap();
        assert!(bytes > 0, "counted in the hub's total");
        hub.advance(30 * DAY);
        assert_eq!(pull(&hub, &smiths, 0).await["records"], json!([]));
        hub.state.hub().expire(hub.now()).unwrap();
        assert_eq!(hub.state.hub().total_bytes().unwrap(), 0);
        // Expired, it holds no request open (also before the sweep).
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r2",
            &request(&smiths, &olga, "r2", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        hub.advance(30 * DAY);
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r3",
            &request(&smiths, &olga, "r3", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    }

    #[tokio::test]
    async fn a_blocked_sender_is_refused_and_its_records_go() {
        let hub = TestHub::new(|c| c.lending.max_blocks = 1);
        let (smiths, brothers, olga) = setup(&hub).await;
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r1",
            &request(&smiths, &olga, "r1", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);

        let path = format!("/api/library/blocks/{}", olga.account);
        let answer = hub
            .send(Method::PUT, &path, Some(&smiths.token), json!({}))
            .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let tombstone = &pull(&hub, &smiths, 1).await["records"][0];
        assert_eq!(
            (tombstone["id"].as_str(), tombstone["data"].is_null()),
            (Some("r1"), true)
        );
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r2",
            &request(&smiths, &olga, "r2", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::FORBIDDEN, "blocked");
        let list = hub.get("/api/library/blocks", Some(&smiths.token)).await;
        assert_eq!(
            list.json()["blocks"],
            json!([{ "account": olga.account, "address": "olga.brothers", "created_at": T0 }])
        );
        // Again: nothing new; a second account over `max_blocks`; its own, nobody.
        let answer = hub
            .send(Method::PUT, &path, Some(&smiths.token), json!({}))
            .await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let ivan = hub.member(&brothers, "ivan", 4).await;
        let answer = hub
            .send(
                Method::PUT,
                &format!("/api/library/blocks/{}", ivan.account),
                Some(&smiths.token),
                json!({}),
            )
            .await;
        refused(&answer, StatusCode::FORBIDDEN, "quota_exceeded");
        let answer = hub
            .send(
                Method::PUT,
                &format!("/api/library/blocks/{}", smiths.owner),
                Some(&smiths.token),
                json!({}),
            )
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        let answer = hub
            .send(
                Method::PUT,
                "/api/library/blocks/00112233445566778899aabbccddeeff",
                Some(&smiths.token),
                json!({}),
            )
            .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        // A member's device does not block for its library.
        let answer = hub
            .send(Method::PUT, &path, Some(&olga.token), json!({}))
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);

        let answer = hub.delete(&path, &smiths.token).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r2",
            &request(&smiths, &olga, "r2", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    }

    async fn reply(hub: &TestHub, token: &str, id: &str, data: &[u8]) -> Answer {
        hub.post(
            "/api/reply",
            Some(token),
            json!({ "id": id, "data": b64(data) }),
        )
        .await
    }

    async fn inbox(hub: &TestHub, device: &Device) -> Vec<Value> {
        let answer = hub.get("/api/sync", Some(&device.token)).await;
        let records = answer.json()["records"].as_array().unwrap().clone();
        records
            .into_iter()
            .filter(|r| r["kind"] == "inbox")
            .collect()
    }

    #[tokio::test]
    async fn a_reply_token_writes_only_inbox_records_into_its_account() {
        let hub = TestHub::new(|c| {
            c.lending.reply_records = 2;
            c.lending.reply_writes_per_day = 8;
        });
        let (smiths, brothers, olga) = setup(&hub).await;
        let ivan = hub.member(&brothers, "ivan", 4).await;
        let (olgas, ivans) = ("o".repeat(43), "i".repeat(43));
        let data = request(&smiths, &olga, "r1", 1, 1);
        let answer = write(&hub, &olga, &smiths, "r1", &data, Some(&olgas)).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let answer = write(
            &hub,
            &ivan,
            &smiths,
            "i1",
            &request(&smiths, &ivan, "i1", 1, 1),
            Some(&ivans),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        // A token's hash is used once.
        let jones = hub.library("jones").await;
        publish_keys(&hub, &jones, 1, 1).await;
        let answer = write(
            &hub,
            &olga,
            &jones,
            "r1",
            &request(&jones, &olga, "r1", 1, 1),
            Some(&olgas),
        )
        .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);

        // Written with Olga's token, it lands in Olga's account as `inbox`.
        let answer = reply(&hub, &olgas, "grant", b"sealed grant").await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let olga_inbox = inbox(&hub, &olga).await;
        assert_eq!(olga_inbox.len(), 1);
        let stored = olga_inbox[0]["id"].as_str().unwrap().to_owned();
        assert_ne!(stored, "grant", "the stored id tells nothing of the writer");
        assert_eq!(olga_inbox[0]["data"], b64(b"sealed grant"));
        assert!(inbox(&hub, &ivan).await.is_empty());
        // The same id overwrites its own record; Ivan's token with the same id writes
        // another one.
        reply(&hub, &olgas, "grant", b"sealed grant 2").await;
        let olga_inbox = inbox(&hub, &olga).await;
        assert_eq!(olga_inbox.len(), 1);
        assert_eq!(
            (olga_inbox[0]["id"].as_str(), &olga_inbox[0]["data"]),
            (Some(stored.as_str()), &json!(b64(b"sealed grant 2")))
        );
        reply(&hub, &ivans, "grant", b"ivan's").await;
        let ivan_inbox = inbox(&hub, &ivan).await;
        assert_ne!(ivan_inbox[0]["id"].as_str(), Some(stored.as_str()));

        // Its limits: the size and the records kept at once.
        let answer = reply(&hub, &olgas, "big", &[0; 4097]).await;
        refused(&answer, StatusCode::PAYLOAD_TOO_LARGE, "too_large");
        assert_eq!(
            reply(&hub, &olgas, "second", b"2").await.status,
            StatusCode::OK
        );
        let answer = reply(&hub, &olgas, "third", b"3").await;
        refused(&answer, StatusCode::FORBIDDEN, "quota_exceeded");
        // It deletes what it wrote, and only that.
        let answer = hub
            .post("/api/reply/delete", Some(&olgas), json!({ "id": "second" }))
            .await;
        assert_eq!(answer.json()["deleted"], true);
        let answer = hub
            .post("/api/reply/delete", Some(&ivans), json!({ "id": "second" }))
            .await;
        assert_eq!(answer.json()["deleted"], false);
        assert_eq!(
            reply(&hub, &olgas, "third", b"3").await.status,
            StatusCode::OK
        );

        // The account's devices delete `inbox` records and write none; the library's
        // token does neither.
        let push = |token: String, record: Value| {
            let hub = &hub;
            async move {
                hub.post("/api/sync", Some(&token), json!({ "records": [record] }))
                    .await
            }
        };
        let answer = push(
            olga.token.clone(),
            json!({ "kind": "inbox", "id": "x", "data": b64(b"x") }),
        )
        .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let answer = hub
            .sync_as(
                &brothers,
                &olga.account,
                Some(json!({ "records": [{ "kind": "inbox", "id": stored, "data": null }] })),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        let answer = push(
            olga.token.clone(),
            json!({ "kind": "inbox", "id": stored, "data": null }),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());

        // A suspended lending library only reads: its reply tokens write nothing.
        let id = hub.state.hub().libraries().unwrap()[0].id;
        let h = hub.state.hub();
        h.set_library_suspended(id, true, "spam", hub.now())
            .unwrap();
        let answer = reply(&hub, &olgas, "grant", b"while suspended").await;
        refused(&answer, StatusCode::FORBIDDEN, "suspended");
        h.set_library_suspended(id, false, "cleared", hub.now())
            .unwrap();
        assert_eq!(
            reply(&hub, &olgas, "grant", b"again").await.status,
            StatusCode::OK
        );

        // Revoked, it writes nothing; a device revokes only its account's tokens.
        let hash = b64(&Sha256::digest(olgas.as_bytes()));
        let answer = hub
            .post(
                "/api/tokens/revoke",
                Some(&ivan.token),
                json!({ "hash": hash }),
            )
            .await;
        assert_eq!(answer.json()["revoked"], false);
        let answer = hub
            .post(
                "/api/tokens/revoke",
                Some(&olga.token),
                json!({ "hash": hash }),
            )
            .await;
        assert_eq!(answer.json()["revoked"], true);
        let answer = reply(&hub, &olgas, "grant", b"again").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        // Withdrawing the request revokes the token given with it.
        let answer = hub
            .post(
                "/api/mailbox/withdraw",
                Some(&ivan.token),
                json!({ "library": smiths.id, "id": "i1" }),
            )
            .await;
        assert_eq!(answer.json()["withdrawn"], true);
        assert_eq!(
            reply(&hub, &ivans, "x", b"x").await.status,
            StatusCode::UNAUTHORIZED
        );
        // Neither a device token nor nothing is a reply token.
        assert_eq!(
            reply(&hub, &olga.token, "x", b"x").await.status,
            StatusCode::UNAUTHORIZED
        );
        let answer = hub
            .post("/api/reply", None, json!({ "id": "x", "data": "eA" }))
            .await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_reply_token_expires_with_its_request_and_is_limited_per_day() {
        let hub = TestHub::new(|c| c.lending.reply_writes_per_day = 2);
        let (smiths, _brothers, olga) = setup(&hub).await;
        let token = "t".repeat(43);
        let answer = write(
            &hub,
            &olga,
            &smiths,
            "r1",
            &request(&smiths, &olga, "r1", 1, 1),
            Some(&token),
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(reply(&hub, &token, "a", b"1").await.status, StatusCode::OK);
        assert_eq!(reply(&hub, &token, "a", b"2").await.status, StatusCode::OK);
        let answer = reply(&hub, &token, "a", b"3").await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        hub.advance(30 * DAY);
        assert_eq!(
            reply(&hub, &token, "a", b"4").await.status,
            StatusCode::UNAUTHORIZED
        );
        hub.state.hub().expire(hub.now()).unwrap();
        // The record it wrote stays the account's.
        assert_eq!(inbox(&hub, &olga).await.len(), 1);
    }

    #[tokio::test]
    async fn read_tokens_are_registered_and_deleted_by_their_library() {
        let hub = TestHub::new(|c| c.lending.max_grants = 1);
        let (smiths, brothers, olga) = setup(&hub).await;
        let (first, second) = (b64(&[1; 32]), b64(&[2; 32]));
        let path = |hash: &str| format!("/api/library/read-tokens/{hash}");
        let put = |token: String, hash: String| {
            let hub = &hub;
            async move {
                hub.send(Method::PUT, &path(&hash), Some(&token), json!({}))
                    .await
            }
        };
        assert_eq!(
            put(smiths.token.clone(), first.clone()).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(smiths.token.clone(), first.clone()).await.status,
            StatusCode::NO_CONTENT,
            "again: no error"
        );
        let answer = put(smiths.token.clone(), second.clone()).await;
        refused(&answer, StatusCode::FORBIDDEN, "quota_exceeded");
        assert_eq!(
            put(brothers.token.clone(), first.clone()).await.status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put(olga.token.clone(), second.clone()).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            put(smiths.token.clone(), "short".into()).await.status,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            hub.delete(&path(&first), &brothers.token).await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            hub.delete(&path(&first), &smiths.token).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(smiths.token.clone(), second).await.status,
            StatusCode::NO_CONTENT
        );
    }

    /// The internal number of the `nth` library made (from 0; `hub libraries` lists
    /// them oldest first).
    fn number(hub: &TestHub, nth: usize) -> i64 {
        hub.state.hub().libraries().unwrap()[nth].id
    }

    #[tokio::test]
    async fn outward_traffic_is_counted_per_library_for_the_day_only() {
        let hub = TestHub::new(|c| {
            c.lending.access_requests_per_day = 1;
            c.lending.reply_writes_per_day = 1;
        });
        let (smiths, brothers, olga) = setup(&hub).await;
        let jones = hub.library("jones").await;
        publish_keys(&hub, &jones, 1, 3).await;
        let (s, b) = (number(&hub, 0), number(&hub, 1));
        let olgas = "o".repeat(43);

        let data = request(&smiths, &olga, "r1", 1, 1);
        let answer = write(&hub, &olga, &smiths, "r1", &data, Some(&olgas)).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // A resend is not counted again; the day's one request is used up.
        write(&hub, &olga, &smiths, "r1", &data, Some(&olgas)).await;
        let answer = write(
            &hub,
            &olga,
            &jones,
            "j1",
            &request(&jones, &olga, "j1", 3, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        // The lending library answers with the reply token.
        assert_eq!(
            reply(&hub, &olgas, "grant", b"sealed").await.status,
            StatusCode::OK
        );
        // A refused reply is the lending library's refusal.
        let answer = reply(&hub, &olgas, "more", b"sealed").await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        // Its audience catalog is read twice; a part that is not there is no read.
        let put = hub
            .put("/api/catalog/a/index", &smiths.token, catalog_blob(64, 1))
            .await;
        assert_eq!(put.status, StatusCode::CREATED);
        add_read_token(&hub, &smiths, "olga-reads-smiths").await;
        for path in ["index", "index", "c/9"] {
            hub.get(&format!("/api/audience/{path}"), Some("olga-reads-smiths"))
                .await;
        }

        hub.state.write_status().unwrap();
        let days = hub.state.hub().library_days(hub.now()).unwrap();
        let smiths_day = &days[&s];
        assert_eq!(
            (
                smiths_day.requests_sent,
                smiths_day.mailbox_received,
                smiths_day.replies,
                smiths_day.audience_reads
            ),
            (0, 1, 1, 2)
        );
        assert_eq!(smiths_day.refused["rate_limited"], 1, "{smiths_day:?}");
        let brothers_day = &days[&b];
        assert_eq!(brothers_day.requests_sent, 1);
        assert_eq!(brothers_day.members_refused["rate_limited"], 1);
        assert!(brothers_day.refused.is_empty(), "{brothers_day:?}");
        assert!(!days.contains_key(&number(&hub, 2)), "nothing reached it");

        // The library's admin sees what the library did, never what its people did.
        let state = hub.get("/api/library/state", Some(&brothers.token)).await;
        let today = &state.json()["today"];
        assert_eq!(today["requests_sent"], 0, "{today}");
        assert_eq!(today["members_refused"], json!({}), "{today}");
        assert_eq!(today["refused"], json!({}), "{today}");
        let state = hub.get("/api/library/state", Some(&smiths.token)).await;
        let today = &state.json()["today"];
        assert_eq!(today["audience_reads"], 2);
        assert_eq!(today["mailbox_received"], 1);
        assert_eq!(today["refused"]["rate_limited"], 1, "its reply token's");

        // The operator sees the hub's sums, and never a person.
        let dir = hub.dir.path();
        let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
        assert_eq!(report.today.requests_sent, 1);
        assert_eq!(report.today.mailbox_received, 1);
        assert_eq!(report.today.replies, 1);
        assert_eq!(report.today.audience_reads, 2);
        assert_eq!(report.counts.mailbox_records, 1);
        assert_eq!(report.counts.read_tokens, 1);
        let text = serde_json::to_string(&report).unwrap();
        for secret in [olga.account.as_str(), "olga", "smiths", "brothers"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }

        // A restarted hub goes on from the day's counts.
        let again = HubState::with_clock(
            Hub::with_config(dir, HubConfig::default()).unwrap(),
            move || T0 + 60,
        );
        again.write_status().unwrap();
        let days = hub.state.hub().library_days(hub.now()).unwrap();
        assert_eq!(days[&s].audience_reads, 2);

        // The next day starts empty; yesterday's rows go.
        hub.advance(DAY);
        assert!(hub.state.hub().library_days(hub.now()).unwrap().is_empty());
        hub.state.write_status().unwrap();
        assert!(
            hub.state
                .hub()
                .library_days(hub.now() - DAY)
                .unwrap()
                .is_empty(),
            "no history"
        );
    }

    #[tokio::test]
    async fn the_operators_mail_pause_refuses_mailbox_and_reply_writes() {
        let hub = TestHub::open();
        let (smiths, brothers, olga) = setup(&hub).await;
        let olgas = "o".repeat(43);
        let data = request(&smiths, &olga, "r1", 1, 1);
        let answer = write(&hub, &olga, &smiths, "r1", &data, Some(&olgas)).await;
        assert_eq!(answer.status, StatusCode::OK);
        let put = hub
            .put("/api/catalog/a/index", &smiths.token, catalog_blob(64, 1))
            .await;
        assert_eq!(put.status, StatusCode::CREATED);
        add_read_token(&hub, &smiths, "olga-reads-smiths").await;

        let now = hub.now();
        let operator = hub.state.hub();
        operator
            .set_mail_pause(Some(now + 3600), "a wave of spam", now)
            .unwrap();
        assert_eq!(operator.mail_paused_until(now).unwrap(), Some(now + 3600));
        let anna = hub.member(&brothers, "anna", 5).await;
        let answer = write(
            &hub,
            &anna,
            &smiths,
            "a1",
            &request(&smiths, &anna, "a1", 1, 1),
            None,
        )
        .await;
        refused(&answer, StatusCode::SERVICE_UNAVAILABLE, "mail_paused");
        assert_eq!(answer.headers[header::RETRY_AFTER], "3600");
        let answer = reply(&hub, &olgas, "grant", b"sealed").await;
        refused(&answer, StatusCode::SERVICE_UNAVAILABLE, "mail_paused");
        // Catalogs are still read; taking back what one sent still works.
        let read = hub
            .get("/api/audience/index", Some("olga-reads-smiths"))
            .await;
        assert_eq!(read.status, StatusCode::OK);
        // The operator's own pause is no limit refusal, but a warning while it lasts.
        assert!(hub.state.counters().refused_today.is_empty());
        let dir = hub.dir.path();
        let report = shelfgauge::hub::status_report(operator, dir, hub.now()).unwrap();
        assert_eq!(report.mail_paused_until, Some(now + 3600));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("paused all mail")),
            "{:?}",
            report.warnings
        );
        let log = operator.log_entries(None, 5).unwrap();
        assert_eq!(log[0].action, "mail-pause");
        assert_eq!(log[0].reason, "a wave of spam");

        // It ends by itself, or the operator lifts it.
        hub.advance(3600);
        assert_eq!(
            reply(&hub, &olgas, "grant", b"sealed").await.status,
            StatusCode::OK
        );
        let now = hub.now();
        operator
            .set_mail_pause(Some(now + 60), "again", now)
            .unwrap();
        operator.set_mail_pause(None, "all quiet", now).unwrap();
        assert_eq!(operator.mail_paused_until(now).unwrap(), None);
        let answer = write(
            &hub,
            &anna,
            &smiths,
            "a1",
            &request(&smiths, &anna, "a1", 1, 1),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        assert_eq!(
            operator.log_entries(None, 1).unwrap()[0].action,
            "mail-resume"
        );
    }

    #[tokio::test]
    async fn a_filling_mailbox_is_warned_about_by_the_librarys_number() {
        let hub = TestHub::new(|c| {
            c.lending.max_mailbox_bytes = 300;
            c.lending.max_record_bytes = 256;
            c.watch.mailbox_percent = 50;
        });
        let (smiths, _brothers, olga) = setup(&hub).await;
        let dir = hub.dir.path();
        let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
        assert!(
            !report.warnings.iter().any(|w| w.contains("mailbox")),
            "{:?}",
            report.warnings
        );
        let data = request(&smiths, &olga, "r1", 1, 1);
        assert_eq!(
            write(&hub, &olga, &smiths, "r1", &data, None).await.status,
            StatusCode::OK
        );
        let report = shelfgauge::hub::status_report(hub.state.hub(), dir, hub.now()).unwrap();
        let s = number(&hub, 0);
        let warning = (report.warnings.iter())
            .find(|w| w.contains("mailbox"))
            .unwrap_or_else(|| panic!("{:?}", report.warnings));
        assert!(
            warning.contains(&format!("library {s} holds 58 %")),
            "{warning}"
        );
        assert!(!warning.contains("smiths"), "{warning}");
        assert_eq!(report.counts.mailbox_bytes, data.len() as u64);
    }
}

/// Letters between people of the hub (V3 Phase 53).
mod mail {
    use super::*;
    use shelfgauge_core::card::KeySet;
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    use shelfgauge_core::mail::{Envelope, From, Letter, mail_key, open, seal};
    use std::collections::BTreeMap;

    const DAY: i64 = 86_400;

    fn id_bytes(hex: &str) -> [u8; 16] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    }

    fn refused(answer: &Answer, status: StatusCode, code: &str) {
        assert_eq!(
            (answer.status, answer.error().as_str()),
            (status, code),
            "{}",
            answer.json()
        );
    }

    /// Puts the mail key of personal key generation `generation` (the personal key
    /// `[seed; 32]`) for `device`'s account.
    async fn put_key(hub: &TestHub, device: &Device, generation: u32, seed: u8) -> Answer {
        let public = mail_key(&[seed; 32]).public();
        hub.send(
            Method::PUT,
            "/api/mail/key",
            Some(&device.token),
            json!({ "generation": generation, "public": b64(&public) }),
        )
        .await
    }

    fn letter(id: &str, text: &str) -> Letter {
        Letter {
            id: id.into(),
            at: T0,
            from: From {
                name: "Someone".into(),
                extra: BTreeMap::new(),
            },
            text: text.into(),
            attachments: vec![],
            auto: false,
            by_person: false,
            reply_to: None,
            quote: None,
            group: None,
            extra: BTreeMap::new(),
        }
    }

    /// A letter `id` from `from` (personal key seed `from_seed`) to `to`'s key
    /// (seed `to_seed`, generation `generation`).
    #[allow(clippy::too_many_arguments)]
    fn sealed(
        from: &Device,
        from_seed: u8,
        to: &str,
        to_seed: u8,
        generation: u32,
        id: &str,
    ) -> Vec<u8> {
        let (sender, recipient) = (id_bytes(&from.account), id_bytes(to));
        seal(
            &mail_key(&[from_seed; 32]),
            &mail_key(&[to_seed; 32]).public(),
            generation,
            &Envelope {
                sender: &sender,
                recipient: &recipient,
                between_hubs: false,
            },
            &letter(id, "Have you read it?"),
            [9; 32],
        )
        .unwrap()
    }

    async fn send(
        hub: &TestHub,
        from: &Device,
        to: &str,
        id: &str,
        generation: u32,
        data: &[u8],
    ) -> Answer {
        hub.post(
            "/api/mail",
            Some(&from.token),
            json!({ "to": to, "id": id, "generation": generation, "from_generation": 1, "data": b64(data) }),
        )
        .await
    }

    async fn pulled(hub: &TestHub, device: &Device) -> Vec<Value> {
        let answer = hub.get("/api/sync?since=0", Some(&device.token)).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        answer.json()["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["kind"] == "mail" && !r["data"].is_null())
            .cloned()
            .collect()
    }

    /// `smiths` with `olga` and `ivan`, both with mail keys (seeds 1 and 2).
    async fn setup(hub: &TestHub) -> (Lib, Device, Device) {
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let ivan = hub.member(&smiths, "ivan", 2).await;
        assert_eq!(
            put_key(hub, &olga, 1, 1).await.status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put_key(hub, &ivan, 1, 2).await.status,
            StatusCode::NO_CONTENT
        );
        (smiths, olga, ivan)
    }

    #[tokio::test]
    async fn a_letter_is_delivered_stamped_and_kept_from_the_library() {
        let hub = TestHub::open();
        let (smiths, olga, ivan) = setup(&hub).await;
        // Olga looks Ivan up: his ids and mail key.
        let found = hub
            .post(
                "/api/lookup",
                Some(&olga.token),
                json!({ "address": "ivan.smiths" }),
            )
            .await;
        assert_eq!(found.status, StatusCode::OK, "{}", found.json());
        let found = found.json();
        assert_eq!(found["kind"], "person");
        assert_eq!(found["account"], ivan.account);
        assert_eq!(found["library"], smiths.id);
        assert_eq!(found["address"], "ivan.smiths");
        assert_eq!(found["mail"]["generation"], 1);
        assert_eq!(found["mail"]["public"], b64(&mail_key(&[2; 32]).public()));
        // By the id too (a key changed since).
        let again = hub
            .post(
                "/api/lookup",
                Some(&olga.token),
                json!({ "account": ivan.account }),
            )
            .await;
        assert_eq!(again.json(), found);

        let data = sealed(&olga, 1, &ivan.account, 2, 1, "l1");
        let first = send(&hub, &olga, &ivan.account, "l1", 1, &data).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.json());
        assert_eq!(first.json()["delivered_at"], T0);
        hub.advance(10);
        // A resend writes nothing twice and answers the first delivery.
        let resend = send(&hub, &olga, &ivan.account, "l1", 1, &data).await;
        assert_eq!(resend.json()["delivered_at"], T0);

        let letters = pulled(&hub, &ivan).await;
        assert_eq!(letters.len(), 1);
        let stamp = &letters[0]["stamp"];
        assert_eq!(stamp["letter"], "l1");
        assert_eq!(stamp["kind"], "person");
        assert_eq!(stamp["sender"], olga.account);
        assert_eq!(stamp["library"], smiths.id);
        assert_eq!(stamp["address"], "olga.smiths");
        assert_eq!(stamp["generation"], 1);
        assert_eq!(stamp["public"], b64(&mail_key(&[1; 32]).public()));
        let bytes = URL_SAFE_NO_PAD
            .decode(letters[0]["data"].as_str().unwrap())
            .unwrap();
        let (sender, recipient) = (id_bytes(&olga.account), id_bytes(&ivan.account));
        let opened = open(
            &mail_key(&[2; 32]),
            &mail_key(&[1; 32]).public(),
            &Envelope {
                sender: &sender,
                recipient: &recipient,
                between_hubs: false,
            },
            "l1",
            &bytes,
        )
        .unwrap();
        assert_eq!(opened.text, "Have you read it?");
        // The sender's own pull has no copy: its Sent is a personal record.
        assert!(pulled(&hub, &olga).await.is_empty());

        // The library's token never gets letters (it would see who writes to whom).
        let as_library = hub.sync_as(&smiths, &ivan.account, None).await;
        assert_eq!(as_library.status, StatusCode::OK);
        let records = as_library.json()["records"].clone();
        assert!(
            records
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["kind"] != "mail"),
            "{records}"
        );
        // Nobody writes a `mail` record by sync; only the account's devices delete one.
        let id = letters[0]["id"].as_str().unwrap().to_owned();
        let forged = hub
            .post(
                "/api/sync",
                Some(&olga.token),
                json!({ "records": [{ "kind": "mail", "id": "x", "data": b64(b"forged") }] }),
            )
            .await;
        assert_eq!(forged.status, StatusCode::FORBIDDEN, "{}", forged.json());
        let by_library = hub
            .sync_as(
                &smiths,
                &ivan.account,
                Some(json!({ "records": [{ "kind": "mail", "id": id, "data": null }] })),
            )
            .await;
        assert_eq!(by_library.status, StatusCode::FORBIDDEN);
        let taken = hub
            .post(
                "/api/sync",
                Some(&ivan.token),
                json!({ "records": [{ "kind": "mail", "id": id, "data": null }] }),
            )
            .await;
        assert!(taken.status.is_success(), "{}", taken.json());
        assert!(pulled(&hub, &ivan).await.is_empty());
        // Resent after it was taken, it comes again (the reader drops it by its id).
        let resend = send(&hub, &olga, &ivan.account, "l1", 1, &data).await;
        assert_eq!(
            resend.json()["delivered_at"],
            hub.now(),
            "the stamp went with it"
        );
    }

    #[tokio::test]
    async fn keys_are_checked_and_go_only_forward() {
        let hub = TestHub::open();
        let smiths = hub.library("smiths").await;
        let olga = hub.member(&smiths, "olga", 1).await;
        let ivan = hub.member(&smiths, "ivan", 2).await;
        put_key(&hub, &olga, 1, 1).await;
        // Ivan has no key yet.
        let found = hub
            .post(
                "/api/lookup",
                Some(&olga.token),
                json!({ "address": "ivan.smiths" }),
            )
            .await;
        assert_eq!(found.json()["mail"], Value::Null);
        let data = sealed(&olga, 1, &ivan.account, 2, 1, "l1");
        refused(
            &send(&hub, &olga, &ivan.account, "l1", 1, &data).await,
            StatusCode::CONFLICT,
            "no_mail_key",
        );
        // Ivan starts his notes anew: generation 2. A letter to generation 1 is stale.
        put_key(&hub, &ivan, 2, 3).await;
        refused(
            &send(&hub, &olga, &ivan.account, "l1", 1, &data).await,
            StatusCode::CONFLICT,
            "stale_keys",
        );
        // A device that missed the new generation cannot put the old key back.
        refused(
            &put_key(&hub, &ivan, 1, 2).await,
            StatusCode::CONFLICT,
            "key_change",
        );
        refused(
            &put_key(&hub, &ivan, 2, 4).await,
            StatusCode::CONFLICT,
            "key_change",
        );
        assert_eq!(
            put_key(&hub, &ivan, 2, 3).await.status,
            StatusCode::NO_CONTENT
        );
        let data = sealed(&olga, 1, &ivan.account, 3, 2, "l2");
        assert_eq!(
            send(&hub, &olga, &ivan.account, "l2", 2, &data)
                .await
                .status,
            StatusCode::OK
        );
        // Olga's other device moves her to generation 2; this device still seals with
        // generation 1: refused, since the hub would stamp her new key and Ivan could
        // not open it. Nothing is delivered.
        put_key(&hub, &olga, 2, 5).await;
        let before = pulled(&hub, &ivan).await.len();
        let old = sealed(&olga, 1, &ivan.account, 3, 2, "l4");
        refused(
            &send(&hub, &olga, &ivan.account, "l4", 2, &old).await,
            StatusCode::CONFLICT,
            "stale_sender_key",
        );
        assert_eq!(pulled(&hub, &ivan).await.len(), before);
        let fresh = sealed(&olga, 5, &ivan.account, 3, 2, "l4");
        let answer = hub
            .post(
                "/api/mail",
                Some(&olga.token),
                json!({ "to": ivan.account, "id": "l4", "generation": 2, "from_generation": 2, "data": b64(&fresh) }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        // Unknown people are answered honestly; a letter to oneself is refused.
        let unknown = hub
            .post(
                "/api/lookup",
                Some(&olga.token),
                json!({ "address": "nobody.smiths" }),
            )
            .await;
        refused(&unknown, StatusCode::NOT_FOUND, "no_such_address");
        let me = sealed(&olga, 5, &olga.account, 5, 2, "l3");
        let answer = hub
            .post(
                "/api/mail",
                Some(&olga.token),
                json!({ "to": olga.account, "id": "l3", "generation": 2, "from_generation": 2, "data": b64(&me) }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        // The library's token sends no letter as a person.
        let answer = hub
            .post(
                "/api/mail",
                Some(&smiths.token),
                json!({ "to": ivan.account, "id": "x", "generation": 2, "from_generation": 1, "data": b64(&data) }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn letters_from_outside_the_library_need_contacts_mode_and_an_allowance() {
        let hub = TestHub::open();
        let (_smiths, _olga, ivan) = setup(&hub).await;
        let brothers = hub.library("brothers").await;
        let anna = hub.member(&brothers, "anna", 3).await;
        put_key(&hub, &anna, 1, 5).await;
        let to_ivan = |id: &str| sealed(&anna, 5, &ivan.account, 2, 1, id);
        // My library only, the default.
        refused(
            &send(&hub, &anna, &ivan.account, "a1", 1, &to_ivan("a1")).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
        let contacts = hub
            .send(
                Method::PUT,
                "/api/mail/settings",
                Some(&ivan.token),
                json!({ "mail_from": "contacts" }),
            )
            .await;
        assert_eq!(contacts.status, StatusCode::NO_CONTENT);
        refused(
            &send(&hub, &anna, &ivan.account, "a1", 1, &to_ivan("a1")).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
        // Allow letters from anna.
        let allowed = hub
            .post(
                "/api/mail/allow",
                Some(&ivan.token),
                json!({ "account": anna.account }),
            )
            .await;
        assert_eq!(allowed.status, StatusCode::NO_CONTENT);
        assert_eq!(
            send(&hub, &anna, &ivan.account, "a1", 1, &to_ivan("a1"))
                .await
                .status,
            StatusCode::OK
        );
        // Anna wrote to Ivan: his answer may come once she takes letters from contacts.
        let to_anna = sealed(&ivan, 2, &anna.account, 5, 1, "i1");
        refused(
            &send(&hub, &ivan, &anna.account, "i1", 1, &to_anna).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
        hub.send(
            Method::PUT,
            "/api/mail/settings",
            Some(&anna.token),
            json!({ "mail_from": "contacts" }),
        )
        .await;
        assert_eq!(
            send(&hub, &ivan, &anna.account, "i1", 1, &to_anna)
                .await
                .status,
            StatusCode::OK
        );
        let settings = hub
            .get("/api/mail/settings", Some(&ivan.token))
            .await
            .json();
        assert_eq!(settings["mail_from"], "contacts");
        assert_eq!(
            settings["allowed"],
            json!([{ "account": anna.account, "address": "anna.brothers" }])
        );
        // A block refuses her in any mode, and she is not told it is a block.
        let blocked = hub
            .post(
                "/api/mail/block",
                Some(&ivan.token),
                json!({ "account": anna.account }),
            )
            .await;
        assert_eq!(blocked.status, StatusCode::NO_CONTENT);
        refused(
            &send(&hub, &anna, &ivan.account, "a2", 1, &to_ivan("a2")).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
        let settings = hub
            .get("/api/mail/settings", Some(&ivan.token))
            .await
            .json();
        assert_eq!(settings["allowed"], json!([]));
        assert_eq!(settings["blocked"][0]["address"], "anna.brothers");
        hub.post(
            "/api/mail/unblock",
            Some(&ivan.token),
            json!({ "account": anna.account }),
        )
        .await;
        refused(
            &send(&hub, &anna, &ivan.account, "a2", 1, &to_ivan("a2")).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
        let bad = hub
            .send(
                Method::PUT,
                "/api/mail/settings",
                Some(&ivan.token),
                json!({ "mail_from": "anyone" }),
            )
            .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "no anyone (S10)");
    }

    #[tokio::test]
    async fn a_blocked_member_of_the_own_library_is_refused() {
        let hub = TestHub::open();
        let (_smiths, olga, ivan) = setup(&hub).await;
        hub.post(
            "/api/mail/block",
            Some(&ivan.token),
            json!({ "account": olga.account }),
        )
        .await;
        let data = sealed(&olga, 1, &ivan.account, 2, 1, "l1");
        refused(
            &send(&hub, &olga, &ivan.account, "l1", 1, &data).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
    }

    #[tokio::test]
    async fn letters_are_limited_per_day_new_correspondents_and_books_first() {
        let hub = TestHub::new(|c| {
            c.mail.letters_per_day = 3;
            c.mail.new_correspondents_per_day = 1;
        });
        let (_smiths, olga, ivan) = setup(&hub).await;
        let brothers = hub.library("brothers").await;
        let (anna, boris) = (
            hub.member(&brothers, "anna", 3).await,
            hub.member(&brothers, "boris", 4).await,
        );
        for (who, seed) in [(&anna, 5), (&boris, 6)] {
            put_key(&hub, who, 1, seed).await;
            hub.send(
                Method::PUT,
                "/api/mail/settings",
                Some(&who.token),
                json!({ "mail_from": "contacts" }),
            )
            .await;
            hub.post(
                "/api/mail/allow",
                Some(&who.token),
                json!({ "account": olga.account }),
            )
            .await;
        }
        let ok = send(
            &hub,
            &olga,
            &anna.account,
            "a1",
            1,
            &sealed(&olga, 1, &anna.account, 5, 1, "a1"),
        )
        .await;
        assert_eq!(ok.status, StatusCode::OK, "{}", ok.json());
        // A second new correspondent today is refused; the first is no longer new.
        let answer = send(
            &hub,
            &olga,
            &boris.account,
            "b1",
            1,
            &sealed(&olga, 1, &boris.account, 6, 1, "b1"),
        )
        .await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "mail_limit");
        assert!(answer.headers.contains_key(header::RETRY_AFTER));
        let again = send(
            &hub,
            &olga,
            &anna.account,
            "a2",
            1,
            &sealed(&olga, 1, &anna.account, 5, 1, "a2"),
        )
        .await;
        assert_eq!(again.status, StatusCode::OK);
        let own = send(
            &hub,
            &olga,
            &ivan.account,
            "i1",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "i1"),
        )
        .await;
        assert_eq!(own.status, StatusCode::OK);
        // The fourth letter of the day.
        let answer = send(
            &hub,
            &olga,
            &ivan.account,
            "i2",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "i2"),
        )
        .await;
        refused(&answer, StatusCode::TOO_MANY_REQUESTS, "mail_limit");
        // A resend is still answered.
        let resend = send(
            &hub,
            &olga,
            &ivan.account,
            "i1",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "i1"),
        )
        .await;
        assert_eq!(resend.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_nearly_full_library_takes_books_before_letters() {
        let hub = TestHub::new(|c| {
            c.quotas.max_bytes = 4000;
            c.mail.quota_percent = 50;
        });
        let (_smiths, olga, ivan) = setup(&hub).await;
        let first = send(
            &hub,
            &olga,
            &ivan.account,
            "l1",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "l1"),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.json());
        // About 600 bytes a letter: the fourth would pass half of 4000.
        let mut refused_at = None;
        for n in 2..10 {
            let id = format!("l{n}");
            let answer = send(
                &hub,
                &olga,
                &ivan.account,
                &id,
                1,
                &sealed(&olga, 1, &ivan.account, 2, 1, &id),
            )
            .await;
            if answer.status != StatusCode::OK {
                refused(&answer, StatusCode::FORBIDDEN, "quota_exceeded");
                refused_at = Some(n);
                break;
            }
        }
        assert!(refused_at.is_some());
        // Books still fit: a personal record of the same size goes in.
        let pushed = hub
            .post(
                "/api/sync",
                Some(&ivan.token),
                json!({ "records": [{ "kind": "p", "id": "x", "data": b64(&[1; 600]) }] }),
            )
            .await;
        assert!(pushed.status.is_success(), "{}", pushed.json());
    }

    /// A key set for `lib` of generation 1 from `seed`, and a card in `mode`.
    /// [`library_keys_only`], and the library's software says it reads letters.
    async fn library_keys(hub: &TestHub, lib: &Lib, seed: u8, mode: &str) {
        library_keys_only(hub, lib, seed, mode, false).await;
        let answer = hub
            .get("/api/library/pending?letters=1", Some(&lib.token))
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    }

    /// Keys from `seed` and a card in `mode` for `lib`.
    async fn library_keys_only(hub: &TestHub, lib: &Lib, seed: u8, mode: &str, letters: bool) {
        let set = KeySet::of(
            1,
            &SealKey::from_seed([seed; 32]),
            &MailKey::from_seed([seed; 32]),
            &SigningKey::from_seed([seed; 32]),
        );
        let answer = hub
            .send(
                Method::PUT,
                "/api/library/keys",
                Some(&lib.token),
                json!({ "keys": set }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let card = shelfgauge_core::card::Card {
            at: T0,
            generation: 1,
            handle: lib.handle.clone(),
            hub: "localhost:8743".into(),
            library: lib.id.clone(),
            mode: mode.into(),
            ..Default::default()
        };
        let signed = card.sign(&SigningKey::from_seed([seed; 32]));
        let body = serde_json::to_value(shelfgauge_core::card::SignedJson::from(&signed)).unwrap();
        let answer = hub
            .send(
                Method::PUT,
                if letters {
                    "/api/library/card?letters=1"
                } else {
                    "/api/library/card"
                },
                Some(&lib.token),
                body,
            )
            .await;
        assert!(answer.status.is_success(), "{}", answer.json());
    }

    /// A letter from `from` to the library `lib` (its mail key from `seed`).
    fn to_library(from: &Device, from_seed: u8, lib: &Lib, seed: u8, id: &str) -> Vec<u8> {
        let (sender, recipient) = (id_bytes(&from.account), id_bytes(&lib.id));
        seal(
            &mail_key(&[from_seed; 32]),
            &MailKey::from_seed([seed; 32]).public(),
            1,
            &Envelope {
                sender: &sender,
                recipient: &recipient,
                between_hubs: false,
            },
            &letter(id, "Do you have Moby-Dick?"),
            [3; 32],
        )
        .unwrap()
    }

    async fn write_library(
        hub: &TestHub,
        from: &Device,
        lib: &Lib,
        id: &str,
        data: &[u8],
    ) -> Answer {
        hub.post(
            "/api/mail",
            Some(&from.token),
            json!({ "to": lib.id, "library": true, "id": id, "generation": 1, "from_generation": 1, "data": b64(data) }),
        )
        .await
    }

    /// The library's reply to `to`, sealed with its mail key from `seed`.
    async fn reply(
        hub: &TestHub,
        lib: &Lib,
        seed: u8,
        to: &Device,
        to_seed: u8,
        in_reply_to: &str,
        id: &str,
    ) -> Answer {
        let (sender, recipient) = (id_bytes(&lib.id), id_bytes(&to.account));
        let mut l = letter(id, "Yes, we have it.");
        l.by_person = true;
        l.reply_to = Some(in_reply_to.into());
        let data = seal(
            &MailKey::from_seed([seed; 32]),
            &mail_key(&[to_seed; 32]).public(),
            1,
            &Envelope {
                sender: &sender,
                recipient: &recipient,
                between_hubs: false,
            },
            &l,
            [4; 32],
        )
        .unwrap();
        hub.post(
            "/api/library/mail",
            Some(&lib.token),
            json!({ "to": to.account, "in_reply_to": in_reply_to, "id": id,
                    "generation": 1, "from_generation": 1, "data": b64(&data) }),
        )
        .await
    }

    /// Automatic letters (V3 Phase 55): a library writes to who asked it (a live reply
    /// token) or wrote to it (a reply allowance), and its right ends with a withdrawal
    /// and with the allowance's days.
    #[tokio::test]
    async fn a_library_writes_automatic_letters_only_to_who_turned_to_it() {
        let hub = TestHub::new(|c| c.libraries.probation_days = 0);
        let (_smiths, olga, ivan) = setup(&hub).await;
        let brothers = hub.library("brothers").await;
        library_keys(&hub, &brothers, 7, "on_request").await;
        // Sealed to generation 1, all the hub can see of a record or a letter.
        let data = to_library(&ivan, 2, &brothers, 7, "a1");
        let auto = async |to: &str, id: &str| {
            let body = json!({ "to": to, "id": id, "generation": 1, "from_generation": 1,
                               "data": b64(&data) });
            hub.post("/api/library/mail/auto", Some(&brothers.token), body)
                .await
        };
        let key = async || {
            let path = format!("/api/library/mail/key/{}", ivan.account);
            hub.get(&path, Some(&brothers.token)).await.status
        };
        let no = |answer| refused(&answer, StatusCode::FORBIDDEN, "no_reply_allowance");

        // Nobody asked: no letter, no key.
        no(auto(&ivan.account, "m1").await);
        assert_eq!(key().await, StatusCode::NOT_FOUND);

        // A request waiting: to its writer alone; a resend is the same letter.
        let asked = hub
            .post(
                "/api/mailbox",
                Some(&ivan.token),
                json!({ "library": brothers.id, "kind": "access_request", "id": "a1",
                        "data": b64(&data), "reply": b64(&[1; 32]) }),
            )
            .await;
        assert_eq!(asked.status, StatusCode::OK, "{}", asked.json());
        assert_eq!(key().await, StatusCode::OK);
        for _ in 0..2 {
            let sent = auto(&ivan.account, "m1").await;
            assert_eq!(sent.status, StatusCode::OK, "{}", sent.json());
        }
        assert_eq!(pulled_letters(&hub, &ivan).await.len(), 1);
        no(auto(&olga.account, "m1").await);

        // Withdrawn: the right is gone.
        let withdrawn = hub
            .post(
                "/api/mailbox/withdraw",
                Some(&ivan.token),
                json!({ "library": brothers.id, "id": "a1" }),
            )
            .await;
        assert_eq!(withdrawn.status, StatusCode::OK, "{}", withdrawn.json());
        no(auto(&ivan.account, "m2").await);
        assert_eq!(key().await, StatusCode::NOT_FOUND);

        // A letter to the library gives it for `library_reply_days`.
        let letter = to_library(&ivan, 2, &brothers, 7, "q1");
        let written = write_library(&hub, &ivan, &brothers, "q1", &letter).await;
        assert_eq!(written.status, StatusCode::OK, "{}", written.json());
        assert_eq!(auto(&ivan.account, "m3").await.status, StatusCode::OK);
        // Counted apart from the admin's replies, and the admin sees them (V3 Phase 56).
        hub.state.write_status().unwrap();
        let today = hub.state.hub().status_today(hub.now()).unwrap();
        assert_eq!((today.letters_automatic, today.letters_replied), (2, 0));
        assert_eq!(today.library_own().letters_automatic, 2);
        // The operator's pause stops them too.
        let now = hub.now();
        let operator = hub.state.hub();
        operator
            .set_mail_pause(Some(now + 600), "spam", now)
            .unwrap();
        refused(
            &auto(&ivan.account, "m5").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "mail_paused",
        );
        operator.set_mail_pause(None, "over", now).unwrap();
        hub.advance(30 * DAY);
        no(auto(&ivan.account, "m4").await);
        assert_eq!(key().await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_library_replies_only_to_a_letter_it_got() {
        let hub = TestHub::open();
        let (smiths, _olga, ivan) = setup(&hub).await;
        let brothers = hub.library("brothers").await;
        // A library whose software does not say it reads letters takes none (it would
        // delete them unread): refused as closed.
        library_keys_only(&hub, &brothers, 7, "on_request", false).await;
        let data = to_library(&ivan, 2, &brothers, 7, "q1");
        refused(
            &write_library(&hub, &ivan, &brothers, "q1", &data).await,
            StatusCode::FORBIDDEN,
            "closed",
        );
        // Said with its card (`letters=1`), as with its pending check: letters come at
        // once after it turns On request.
        let cousins = hub.library("cousins").await;
        library_keys_only(&hub, &cousins, 9, "on_request", true).await;
        let to_cousins = to_library(&ivan, 2, &cousins, 9, "c1");
        let written = write_library(&hub, &ivan, &cousins, "c1", &to_cousins).await;
        assert_eq!(written.status, StatusCode::OK, "{}", written.json());
        library_keys(&hub, &brothers, 7, "closed").await;
        // A closed library takes no letters.
        let data = to_library(&ivan, 2, &brothers, 7, "q1");
        refused(
            &write_library(&hub, &ivan, &brothers, "q1", &data).await,
            StatusCode::FORBIDDEN,
            "closed",
        );
        library_keys(&hub, &brothers, 7, "on_request").await;
        let written = write_library(&hub, &ivan, &brothers, "q1", &data).await;
        assert_eq!(written.status, StatusCode::OK, "{}", written.json());
        // A member writes to their own library's address: refused.
        library_keys(&hub, &smiths, 8, "on_request").await;
        refused(
            &write_library(
                &hub,
                &ivan,
                &smiths,
                "q2",
                &to_library(&ivan, 2, &smiths, 8, "q2"),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "own_library",
        );

        // The library pulls it as a `letter` and opens it with its mail key.
        let pulled = hub
            .get("/api/library/mailbox?since=0", Some(&brothers.token))
            .await
            .json();
        let record = &pulled["records"][0];
        assert_eq!(record["kind"], "letter");
        assert_eq!(record["sender"]["address"], "ivan.smiths");
        let bytes = URL_SAFE_NO_PAD
            .decode(record["data"].as_str().unwrap())
            .unwrap();
        let (sender, recipient) = (id_bytes(&ivan.account), id_bytes(&brothers.id));
        let opened = open(
            &MailKey::from_seed([7; 32]),
            &mail_key(&[2; 32]).public(),
            &Envelope {
                sender: &sender,
                recipient: &recipient,
                between_hubs: false,
            },
            "q1",
            &bytes,
        )
        .unwrap();
        assert_eq!(opened.text, "Do you have Moby-Dick?");

        // It replies, even though Ivan takes letters from his library only.
        let answer = reply(&hub, &brothers, 7, &ivan, 2, "q1", "r1").await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        let letters = pulled_letters(&hub, &ivan).await;
        assert_eq!(letters[0]["stamp"]["kind"], "library");
        assert_eq!(letters[0]["stamp"]["sender"], brothers.id);
        assert_eq!(letters[0]["stamp"]["address"], "brothers");
        // With the library's mail key, for the reader to open it and check its pin.
        assert_eq!(
            letters[0]["stamp"]["public"],
            b64(&MailKey::from_seed([7; 32]).public())
        );
        // Several replies within the allowance; the library deleting the record keeps it.
        hub.post(
            "/api/library/mailbox/delete",
            Some(&brothers.token),
            json!({ "ids": ["q1"] }),
        )
        .await;
        assert_eq!(
            reply(&hub, &brothers, 7, &ivan, 2, "q1", "r2").await.status,
            StatusCode::OK
        );
        // Not to someone who did not write, nor naming another letter.
        let olga2 = hub.member(&smiths, "olga2", 5).await;
        put_key(&hub, &olga2, 1, 9).await;
        refused(
            &reply(&hub, &brothers, 7, &olga2, 9, "q1", "r3").await,
            StatusCode::FORBIDDEN,
            "no_reply_allowance",
        );
        refused(
            &reply(&hub, &brothers, 7, &ivan, 2, "q9", "r4").await,
            StatusCode::FORBIDDEN,
            "no_reply_allowance",
        );
        // A device cannot reply as a library.
        let answer = hub
            .post(
                "/api/library/mail",
                Some(&ivan.token),
                json!({ "to": ivan.account, "in_reply_to": "q1", "id": "x", "generation": 1, "from_generation": 1, "data": "AA" }),
            )
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN);
        // After library_reply_days the allowance is gone; a new letter renews it.
        hub.advance(30 * DAY);
        refused(
            &reply(&hub, &brothers, 7, &ivan, 2, "q1", "r5").await,
            StatusCode::FORBIDDEN,
            "no_reply_allowance",
        );
        let data = to_library(&ivan, 2, &brothers, 7, "q3");
        assert_eq!(
            write_library(&hub, &ivan, &brothers, "q3", &data)
                .await
                .status,
            StatusCode::OK
        );
        assert_eq!(
            reply(&hub, &brothers, 7, &ivan, 2, "q3", "r6").await.status,
            StatusCode::OK
        );

        // Ivan changes keys before the library pulls: the letter is served with the key
        // it was written with, so it still opens.
        let data = to_library(&ivan, 2, &brothers, 7, "q4");
        let written = write_library(&hub, &ivan, &brothers, "q4", &data).await;
        assert_eq!(written.status, StatusCode::OK, "{}", written.json());
        put_key(&hub, &ivan, 2, 12).await;
        let pulled = hub
            .get("/api/library/mailbox?since=0", Some(&brothers.token))
            .await
            .json();
        let record = (pulled["records"].as_array().unwrap().iter())
            .find(|r| r["id"] == "q4")
            .unwrap()
            .clone();
        assert_eq!(record["sender"]["mail"]["generation"], 1);
        assert_eq!(
            record["sender"]["mail"]["public"],
            b64(&mail_key(&[2; 32]).public())
        );
        // The library may ask for the key now (Ivan wrote), never for someone else's.
        let key = hub
            .get(
                &format!("/api/library/mail/key/{}", ivan.account),
                Some(&brothers.token),
            )
            .await;
        assert_eq!(key.status, StatusCode::OK, "{}", key.json());
        assert_eq!(key.json()["generation"], 2);
        let key = hub
            .get(
                &format!("/api/library/mail/key/{}", olga2.account),
                Some(&brothers.token),
            )
            .await;
        assert_eq!(key.status, StatusCode::NOT_FOUND);
        // Nor with a device's token, nor after the allowance.
        let key = hub
            .get(
                &format!("/api/library/mail/key/{}", ivan.account),
                Some(&ivan.token),
            )
            .await;
        assert_eq!(key.status, StatusCode::FORBIDDEN);
        hub.advance(31 * DAY);
        let key = hub
            .get(
                &format!("/api/library/mail/key/{}", ivan.account),
                Some(&brothers.token),
            )
            .await;
        assert_eq!(key.status, StatusCode::NOT_FOUND);
    }

    async fn pulled_letters(hub: &TestHub, device: &Device) -> Vec<Value> {
        pulled(hub, device).await
    }

    #[tokio::test]
    async fn probation_and_the_operators_pause_stop_letters() {
        let hub = TestHub::new(|c| c.libraries.probation_days = 14);
        let (_smiths, olga, ivan) = setup(&hub).await;
        let brothers = hub.library("brothers").await;
        let anna = hub.member(&brothers, "anna", 3).await;
        put_key(&hub, &anna, 1, 5).await;
        hub.send(
            Method::PUT,
            "/api/mail/settings",
            Some(&ivan.token),
            json!({ "mail_from": "contacts" }),
        )
        .await;
        hub.post(
            "/api/mail/allow",
            Some(&ivan.token),
            json!({ "account": anna.account }),
        )
        .await;
        // A library in probation writes within itself only.
        refused(
            &send(
                &hub,
                &anna,
                &ivan.account,
                "a1",
                1,
                &sealed(&anna, 5, &ivan.account, 2, 1, "a1"),
            )
            .await,
            StatusCode::FORBIDDEN,
            "probation",
        );
        assert_eq!(
            send(
                &hub,
                &olga,
                &ivan.account,
                "o1",
                1,
                &sealed(&olga, 1, &ivan.account, 2, 1, "o1")
            )
            .await
            .status,
            StatusCode::OK
        );
        let now = hub.now();
        hub.state
            .hub()
            .set_mail_pause(Some(now + 600), "spam", now)
            .unwrap();
        let answer = send(
            &hub,
            &olga,
            &ivan.account,
            "o2",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "o2"),
        )
        .await;
        refused(&answer, StatusCode::SERVICE_UNAVAILABLE, "mail_paused");
    }

    #[tokio::test]
    async fn letters_are_counted_per_library_for_the_operator() {
        let hub = TestHub::open();
        let (_smiths, olga, ivan) = setup(&hub).await;
        send(
            &hub,
            &olga,
            &ivan.account,
            "l1",
            1,
            &sealed(&olga, 1, &ivan.account, 2, 1, "l1"),
        )
        .await;
        hub.state.write_status().unwrap();
        let library = hub.state.hub().libraries().unwrap()[0].id;
        let days = hub.state.hub().library_days(hub.now()).unwrap();
        let day = &days[&library];
        assert_eq!(day.letters_sent, 1);
        assert_eq!(
            day.library_own().letters_sent,
            0,
            "the admin does not see it"
        );
    }

    /// Group conversations on one hub (V3 Phase 53.1): copies delivered by passes.
    mod groups {
        use super::*;
        use shelfgauge_core::group::{pass, pass_text};

        const SECRET: [u8; 32] = [0x42; 32];

        fn pass_of(member: &Device) -> String {
            pass_text(&pass(&SECRET, &id_bytes(&member.account)))
        }

        async fn join(hub: &TestHub, member: &Device, pass: &str) -> Answer {
            hub.post(
                "/api/mail/pass",
                Some(&member.token),
                json!({ "pass": pass }),
            )
            .await
        }

        async fn leave(hub: &TestHub, member: &Device, pass: &str) -> Answer {
            hub.post(
                "/api/mail/pass/revoke",
                Some(&member.token),
                json!({ "pass": pass }),
            )
            .await
        }

        /// One copy for `to` (key seed `seed`) of letter `id` from `from` (seed 1).
        fn copy(from: &Device, from_seed: u8, to: &Device, seed: u8, id: &str) -> Value {
            json!({
                "to": to.account,
                "generation": 1,
                "pass": pass_of(to),
                "data": b64(&sealed(from, from_seed, &to.account, seed, 1, id)),
            })
        }

        async fn send_group(hub: &TestHub, from: &Device, id: &str, copies: Vec<Value>) -> Answer {
            hub.post(
                "/api/mail/group",
                Some(&from.token),
                json!({ "id": id, "from_generation": 1, "copies": copies }),
            )
            .await
        }

        /// The error of each copy in the answer (`None` for a delivered one).
        fn outcomes(answer: &Answer) -> Vec<Option<String>> {
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
            answer.json()["copies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["error"].as_str().map(str::to_owned))
                .collect()
        }

        /// `smiths` with Olga and Ivan (seeds 1, 2), `brothers` with Anna (seed 5).
        async fn three(hub: &TestHub) -> (Device, Device, Device) {
            let (_smiths, olga, ivan) = setup(hub).await;
            let brothers = hub.library("brothers").await;
            let anna = hub.member(&brothers, "anna", 3).await;
            put_key(hub, &anna, 1, 5).await;
            (olga, ivan, anna)
        }

        #[tokio::test]
        async fn a_group_letter_is_taken_by_the_pass_alone() {
            let hub = TestHub::open();
            let (olga, ivan, anna) = three(&hub).await;
            // Nobody joined: refused in one library too, and across libraries.
            let answer = send_group(
                &hub,
                &olga,
                "g1",
                vec![
                    copy(&olga, 1, &ivan, 2, "g1"),
                    copy(&olga, 1, &anna, 5, "g1"),
                ],
            )
            .await;
            let not = Some("not_allowed".to_owned());
            assert_eq!(outcomes(&answer), [not.clone(), not.clone()]);
            assert!(pulled(&hub, &ivan).await.is_empty());
            // Both join; Anna keeps her library-only mode.
            for m in [&ivan, &anna] {
                let joined = join(&hub, m, &pass_of(m)).await;
                assert_eq!(joined.status, StatusCode::OK, "{}", joined.json());
                assert_eq!(joined.json()["passes"], 1);
            }
            let answer = send_group(
                &hub,
                &olga,
                "g2",
                vec![
                    copy(&olga, 1, &ivan, 2, "g2"),
                    copy(&olga, 1, &anna, 5, "g2"),
                ],
            )
            .await;
            assert_eq!(outcomes(&answer), [None, None]);
            assert_eq!(answer.json()["copies"][1]["to"], anna.account);
            let letters = pulled(&hub, &anna).await;
            assert_eq!(letters.len(), 1);
            assert_eq!(letters[0]["stamp"]["sender"], olga.account);
            assert_eq!(letters[0]["stamp"]["letter"], "g2");
            // A resend writes nothing twice.
            hub.advance(10);
            let again = send_group(&hub, &olga, "g2", vec![copy(&olga, 1, &anna, 5, "g2")]).await;
            assert_eq!(again.json()["copies"][0]["delivered_at"], T0);
            assert_eq!(pulled(&hub, &anna).await.len(), 1);
            // Anna writes to Ivan of another library by his pass.
            let answer = send_group(&hub, &anna, "a1", vec![copy(&anna, 5, &ivan, 2, "a1")]).await;
            assert_eq!(outcomes(&answer), [None]);
            // A pass opens nobody to ordinary letters.
            refused(
                &send(
                    &hub,
                    &olga,
                    &anna.account,
                    "o1",
                    1,
                    &sealed(&olga, 1, &anna.account, 5, 1, "o1"),
                )
                .await,
                StatusCode::FORBIDDEN,
                "not_allowed",
            );
            // Another member's pass does not open Ivan's copy.
            let mut wrong = copy(&olga, 1, &ivan, 2, "g3");
            wrong["pass"] = json!(pass_of(&anna));
            assert_eq!(
                outcomes(&send_group(&hub, &olga, "g3", vec![wrong]).await),
                std::slice::from_ref(&not)
            );
            // Ivan leaves: his pass is revoked, and the group's letters stop.
            let left = leave(&hub, &ivan, &pass_of(&ivan)).await;
            assert_eq!(left.json()["passes"], 0);
            let answer = send_group(
                &hub,
                &olga,
                "g4",
                vec![
                    copy(&olga, 1, &ivan, 2, "g4"),
                    copy(&olga, 1, &anna, 5, "g4"),
                ],
            )
            .await;
            assert_eq!(outcomes(&answer), [not, None]);
        }

        #[tokio::test]
        async fn a_block_and_probation_hold_over_a_pass() {
            let hub = TestHub::new(|c| c.libraries.probation_days = 14);
            let (olga, ivan, anna) = three(&hub).await;
            for m in [&olga, &ivan] {
                join(&hub, m, &pass_of(m)).await;
            }
            // Anna's library is in probation: nothing to another library, by pass too.
            let answer = send_group(&hub, &anna, "a1", vec![copy(&anna, 5, &ivan, 2, "a1")]).await;
            assert_eq!(outcomes(&answer), [Some("probation".to_owned())]);
            // Within one library a block refuses as a missing pass does.
            hub.post(
                "/api/mail/block",
                Some(&ivan.token),
                json!({ "account": olga.account }),
            )
            .await;
            let answer = send_group(&hub, &olga, "o1", vec![copy(&olga, 1, &ivan, 2, "o1")]).await;
            assert_eq!(outcomes(&answer), [Some("not_allowed".to_owned())]);
            assert_eq!(
                answer.json()["copies"][0]["message"],
                "this person takes no letters from you"
            );
        }

        #[tokio::test]
        async fn one_refused_copy_leaves_the_others_and_the_request_counts_once() {
            let hub = TestHub::new(|c| c.mail.letters_per_day = 2);
            let (olga, ivan, anna) = three(&hub).await;
            join(&hub, &anna, &pass_of(&anna)).await;
            // Ivan has not joined: his copy alone is refused.
            let answer = send_group(
                &hub,
                &olga,
                "g1",
                vec![
                    copy(&olga, 1, &ivan, 2, "g1"),
                    copy(&olga, 1, &anna, 5, "g1"),
                ],
            )
            .await;
            assert_eq!(outcomes(&answer), [Some("not_allowed".to_owned()), None]);
            join(&hub, &ivan, &pass_of(&ivan)).await;
            // A copy sealed to an old key is refused alone; Send again with the new one.
            let mut stale = copy(&olga, 1, &ivan, 2, "g2");
            stale["generation"] = json!(7);
            let answer = send_group(
                &hub,
                &olga,
                "g2",
                vec![stale, copy(&olga, 1, &anna, 5, "g2")],
            )
            .await;
            assert_eq!(outcomes(&answer), [Some("stale_keys".to_owned()), None]);
            // Two requests of two copies: two letters of the day. The third waits, but a
            // resend of a copy already there is still answered.
            let answer = send_group(&hub, &olga, "g3", vec![copy(&olga, 1, &ivan, 2, "g3")]).await;
            assert_eq!(outcomes(&answer), [Some("mail_limit".to_owned())]);
            let resend = send_group(&hub, &olga, "g2", vec![copy(&olga, 1, &anna, 5, "g2")]).await;
            assert_eq!(outcomes(&resend), [None]);
            // Send again of the refused copy is a new delivery: it waits too.
            let again = send_group(&hub, &olga, "g2", vec![copy(&olga, 1, &ivan, 2, "g2")]).await;
            assert_eq!(outcomes(&again), [Some("mail_limit".to_owned())]);
            assert!(answer.json()["copies"][0]["message"].is_string());
            // The operator sees both refusals, though the answers are `200`; a copy not
            // allowed or sealed to an old key is no limit (V3 Phase 56).
            let many = vec![
                copy(&olga, 1, &ivan, 2, "g4"),
                copy(&olga, 1, &anna, 5, "g4"),
            ];
            let limit = Some("mail_limit".to_owned());
            assert_eq!(
                outcomes(&send_group(&hub, &olga, "g4", many).await),
                [limit.clone(), limit]
            );
            let counted = std::collections::BTreeMap::from([("mail_limit".to_owned(), 3)]);
            assert_eq!(
                hub.state.counters().refused_today,
                counted,
                "once per request, however many copies"
            );
            hub.state.write_status().unwrap();
            let today = hub.state.hub().status_today(hub.now()).unwrap();
            assert_eq!(today.members_refused, counted);
            assert_eq!(today.letters_sent, 2);
            // The operator's pause stops a group letter whole, and is no limit.
            let now = hub.now();
            (hub.state.hub())
                .set_mail_pause(Some(now + 600), "spam", now)
                .unwrap();
            refused(
                &send_group(&hub, &olga, "g5", vec![copy(&olga, 1, &anna, 5, "g5")]).await,
                StatusCode::SERVICE_UNAVAILABLE,
                "mail_paused",
            );
            assert_eq!(hub.state.counters().refused_today, counted);
        }

        #[tokio::test]
        async fn a_request_carries_at_most_group_members_less_one_copies() {
            let hub = TestHub::new(|c| {
                c.mail.max_letter_bytes = 65_536;
                c.mail.group_members = 64;
                c.libraries.max_members = 64;
                c.libraries.invites_per_day = 0;
                c.limits.public_requests_per_hour = 1000;
            });
            let smiths = hub.library("smiths").await;
            let brothers = hub.library("brothers").await;
            let olga = hub.member(&smiths, "olga", 1).await;
            put_key(&hub, &olga, 1, 1).await;
            let mut members = Vec::new();
            for n in 0..64u8 {
                let lib = if n < 32 { &smiths } else { &brothers };
                let m = hub.member(lib, &format!("reader{n}"), 10 + n).await;
                put_key(&hub, &m, 1, 10 + n).await;
                join(&hub, &m, &pass_of(&m)).await;
                members.push(m);
            }
            // The largest letter: a text that seals to about 64 000 bytes.
            let big = |to: &Device, seed: u8| {
                let (sender, recipient) = (id_bytes(&olga.account), id_bytes(&to.account));
                let sealed = seal(
                    &mail_key(&[1; 32]),
                    &mail_key(&[seed; 32]).public(),
                    1,
                    &Envelope {
                        sender: &sender,
                        recipient: &recipient,
                        between_hubs: false,
                    },
                    &letter("big", &"ж".repeat(30_000)),
                    [9; 32],
                )
                .unwrap();
                assert!(
                    sealed.len() > 60_000 && sealed.len() <= 65_536,
                    "{}",
                    sealed.len()
                );
                json!({ "to": to.account, "generation": 1, "pass": pass_of(to), "data": b64(&sealed) })
            };
            let copies: Vec<Value> = (members.iter().enumerate())
                .map(|(n, m)| big(m, 10 + n as u8))
                .collect();
            let too_many = send_group(&hub, &olga, "big", copies.clone()).await;
            refused(&too_many, StatusCode::BAD_REQUEST, "bad_request");
            let answer = send_group(&hub, &olga, "big", copies[..63].to_vec()).await;
            assert_eq!(outcomes(&answer), vec![None; 63]);
            // The same member twice, and no copies, are refused.
            let twice = vec![copies[0].clone(), copies[0].clone()];
            refused(
                &send_group(&hub, &olga, "big", twice).await,
                StatusCode::BAD_REQUEST,
                "bad_request",
            );
            refused(
                &send_group(&hub, &olga, "big", vec![]).await,
                StatusCode::BAD_REQUEST,
                "bad_request",
            );
        }

        #[tokio::test]
        async fn passes_are_limited_and_go_with_a_new_personal_key() {
            let hub = TestHub::new(|c| c.mail.groups_per_account = 2);
            let (olga, ivan, _anna) = three(&hub).await;
            let p = |n: u8| pass_text(&pass(&[n; 32], &id_bytes(&ivan.account)));
            assert_eq!(join(&hub, &ivan, &p(1)).await.json()["passes"], 1);
            assert_eq!(join(&hub, &ivan, &p(2)).await.json()["passes"], 2);
            // At the limit: a held one again changes nothing, a new one is refused.
            assert_eq!(join(&hub, &ivan, &p(2)).await.json()["passes"], 2);
            let full = join(&hub, &ivan, &p(3)).await;
            refused(&full, StatusCode::FORBIDDEN, "quota_exceeded");
            assert_eq!(full.json()["message"], "the quota of groups is used up");
            let settings = hub.get("/api/mail/settings", Some(&ivan.token)).await;
            assert_eq!(settings.json()["passes"], 2);
            assert_eq!(settings.json()["groups_per_account"], 2);
            assert_eq!(settings.json()["group_members"], 20);
            assert_eq!(settings.json()["max_letter_bytes"], 16_384);
            // A malformed pass is refused before anything.
            refused(
                &join(&hub, &ivan, "short").await,
                StatusCode::BAD_REQUEST,
                "bad_request",
            );
            // Ivan starts his notes anew: a new mail key generation, and his passes go
            // (the secrets went with his records; the starters invite him again).
            put_key(&hub, &ivan, 2, 3).await;
            let settings = hub.get("/api/mail/settings", Some(&ivan.token)).await;
            assert_eq!(settings.json()["passes"], 0);
            // The same key again keeps what he joins after it.
            join(&hub, &ivan, &p(1)).await;
            put_key(&hub, &ivan, 2, 3).await;
            let settings = hub.get("/api/mail/settings", Some(&ivan.token)).await;
            assert_eq!(settings.json()["passes"], 1);
            // The limits are published.
            let info = hub.get("/api/info", None).await.json();
            assert_eq!(info["mail"]["groups_per_account"], 2);
            assert_eq!(info["mail"]["group_members"], 20);
            let _ = olga;
        }
    }
}
