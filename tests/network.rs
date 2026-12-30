//! Exchange between hubs (V3 Phase 58, `shelfgauge::hub::network`): real hubs on
//! loopback ports, each named `127.0.0.1:<port>` and listed in the others'
//! `[network] private_peers`, and a made-up hub ([`Fake`]) for what a hostile one does.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use shelfgauge::hub::AccountId;
use shelfgauge::hub::config::{Exchange, HubConfig};
use shelfgauge::hub::network::{Envelope, FORWARD_PATH, FORWARD_VERSION, Rule, SIGNATURE_HEADER};
use shelfgauge::hub_client::{access, audience};
use shelfgauge_core::access::{
    Binding, BookRequest, Grant, Message, REMOVED, Request, open_answer, open_message,
    seal_book_request, seal_request, token_hash, token_text,
};
use shelfgauge_core::card::{Found, Verdict, judge};
use shelfgauge_core::crypto::{SealKey, SignLabel, SigningKey, sign};
use shelfgauge_core::mail::{self, Letter, mail_key};
use shelfgauge_core::network::network_id;

use common::hub::{Lib, TestHub, open_folder, outsider, read_audience, showcase_library};

fn now() -> i64 {
    shelfgauge::annotations::now()
}

fn name_of(listener: &std::net::TcpListener) -> String {
    listener.local_addr().unwrap().to_string()
}

/// The settings of a hub `name` that may call `peers`.
fn networked(config: &mut HubConfig, name: &str, peers: &[&str]) {
    config.libraries.probation_days = 0;
    config.network.name = name.to_owned();
    config.network.private_peers = peers.iter().map(|p| (*p).to_owned()).collect();
}

/// A hub that may call `peers`, with `edit` applied.
async fn hub_with(peers: &[&str], edit: impl FnOnce(&mut HubConfig)) -> TestHub {
    let listener = TestHub::listener();
    let name = name_of(&listener);
    TestHub::start_on(listener, |config| {
        networked(config, &name, peers);
        edit(config);
    })
    .await
}

/// Two hubs that may call each other.
async fn two_hubs() -> (TestHub, TestHub) {
    two_hubs_with(|_| {}).await
}

/// Two hubs that may call each other, with `edit` applied to both.
async fn two_hubs_with(edit: impl Fn(&mut HubConfig)) -> (TestHub, TestHub) {
    let (a, b) = (TestHub::listener(), TestHub::listener());
    let (one, two) = (name_of(&a), name_of(&b));
    (
        TestHub::start_on(a, |c| {
            networked(c, &one, &[&two]);
            edit(c);
        })
        .await,
        TestHub::start_on(b, |c| {
            networked(c, &two, &[&one]);
            edit(c);
        })
        .await,
    )
}

/// Publishes the library's keys and card.
async fn publish(lib: &Lib) {
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
}

/// A device looks `address` up on its own hub.
async fn lookup(hub: &TestHub, token: &str, address: &str) -> (StatusCode, Value) {
    let body = json!({ "address": address });
    hub.api(Method::POST, "lookup", Some(token), Some(body))
        .await
}

/// What a [`Fake`] hub answers.
#[derive(Clone)]
struct Script {
    /// The name its `/api/info` gives.
    name: String,
    /// The key it publishes.
    seed: u8,
    /// Answers `/api/info` with this instead.
    info: Option<fn() -> Response>,
    /// The answer to a call.
    answer: (StatusCode, Value),
    /// How long it takes to answer a call.
    delay: Duration,
    /// The calls it got: `/api/info` reads, and forwarded envelopes.
    infos: usize,
    calls: Vec<Value>,
}

/// A hub of the test's own making.
struct Fake {
    name: String,
    script: Arc<Mutex<Script>>,
}

impl Fake {
    async fn start() -> Self {
        let listener = TestHub::listener();
        listener.set_nonblocking(true).unwrap();
        let name = name_of(&listener);
        let script = Arc::new(Mutex::new(Script {
            name: name.clone(),
            seed: 1,
            info: None,
            answer: (StatusCode::NOT_FOUND, json!({ "error": "no_such_address" })),
            delay: Duration::ZERO,
            infos: 0,
            calls: Vec::new(),
        }));
        let (info, forward) = (Arc::clone(&script), Arc::clone(&script));
        let app = axum::Router::new()
            .route(
                "/api/info",
                get(async move || {
                    let mut s = info.lock().unwrap();
                    s.infos += 1;
                    if let Some(info) = s.info {
                        return info();
                    }
                    let public = SigningKey::from_seed([s.seed; 32]).public();
                    Json(json!({
                        "service": "shelfgauge-hub",
                        "network": {
                            "v": 1, "name": s.name, "generation": 1,
                            "public": URL_SAFE_NO_PAD.encode(public),
                        },
                    }))
                    .into_response()
                }),
            )
            .route(
                FORWARD_PATH,
                post(async move |Json(body): Json<Value>| {
                    let ((status, answer), delay) = {
                        let mut s = forward.lock().unwrap();
                        s.calls.push(body);
                        (s.answer.clone(), s.delay)
                    };
                    tokio::time::sleep(delay).await;
                    (status, Json(answer))
                }),
            );
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { name, script }
    }

    fn edit(&self, edit: impl FnOnce(&mut Script)) {
        edit(&mut self.script.lock().unwrap());
    }

    fn infos(&self) -> usize {
        self.script.lock().unwrap().infos
    }

    fn calls(&self) -> usize {
        self.script.lock().unwrap().calls.len()
    }

    /// A lookup of `handle` from this hub to `to`.
    fn envelope(&self, to: &TestHub, handle: &str) -> Envelope {
        Envelope {
            v: FORWARD_VERSION,
            from: self.name.clone(),
            to: to.name.clone(),
            at: now(),
            op: "lookup".into(),
            body: json!({ "handle": handle }),
        }
    }
}

/// Sends `body` to `to` as a call between hubs, signed with the key of `seed`.
async fn send_signed(to: &TestHub, body: Vec<u8>, seed: u8) -> (StatusCode, Value) {
    let signature = sign(
        &SigningKey::from_seed([seed; 32]),
        SignLabel::HubStamp,
        &body,
    );
    let url = format!("{}{FORWARD_PATH}", to.url);
    tokio::task::spawn_blocking(move || {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        let mut response = agent
            .post(url)
            .header("Content-Type", "application/json")
            .header(SIGNATURE_HEADER, URL_SAFE_NO_PAD.encode(signature))
            .send(&body[..])
            .unwrap();
        let status = response.status();
        let text = response.body_mut().read_to_string().unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    })
    .await
    .unwrap()
}

async fn send(to: &TestHub, envelope: &Envelope, seed: u8) -> (StatusCode, Value) {
    send_signed(to, serde_json::to_vec(envelope).unwrap(), seed).await
}

/// Checks a refusal: its status and code.
#[track_caller]
fn refused(answer: (StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!((answer.0, &answer.1["error"]), (status, &json!(code)));
}

/// Anyone can send a call: JSON nested through `serde_json`'s private `RawValue` key got
/// past its depth limit and overflowed the stack, which ended the whole hub
/// (RUSTSEC-2026-0650).
#[tokio::test]
async fn deeply_nested_json_does_not_end_the_hub() {
    let hub = hub_with(&[], |_| {}).await;
    let mut nested = "1".to_string();
    for _ in 0..80 {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    let body =
        format!(r#"{{"v":1,"from":"a.example","to":"b.example","at":0,"op":"x","body":{nested}}}"#);
    assert!(body.len() < shelfgauge::hub::network::FORWARD_BODY_LIMIT);
    let (status, _) = send_signed(&hub, body.into_bytes(), 1).await;
    assert!(status.is_client_error(), "{status}");
}

/// A person of one hub finds a library of the other by its address, with the card and
/// keys the reader can check; both hubs then know each other's key.
#[tokio::test]
async fn a_library_of_another_hub_is_looked_up() {
    let (one, two) = two_hubs().await;
    let here = Lib::registered(&one).await;
    let there = Lib::registered(&two).await;
    publish(&there).await;
    let phone = here.phone(&one).await;
    let address = format!("{}@{}", there.hub_library().handle, two.name);
    let (status, found) = lookup(&one, &phone.token, &address).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    let found: Found = serde_json::from_value(found).unwrap();
    assert_eq!(
        found.library,
        there.hub_library().library_id.to_string(),
        "the library's own id, which its card is signed for"
    );
    let judged = judge(&found, &address, &two.name, None, now());
    assert_eq!(judged.verdict, Verdict::New);
    assert!(judged.card.is_some(), "the card is signed for that hub");
    // A handle nobody has.
    let nobody = format!("nobody@{}", two.name);
    refused(
        lookup(&one, &phone.token, &nobody).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    let (at_one, at_two) = (
        one.state.hub().peers().unwrap(),
        two.state.hub().peers().unwrap(),
    );
    assert_eq!((at_one.len(), at_two.len()), (1, 1));
    assert_eq!((&at_one[0].name, at_one[0].sent), (&two.name, 2));
    assert_eq!((&at_two[0].name, at_two[0].received), (&one.name, 2));
    assert!(at_one[0].public.is_some() && at_two[0].public.is_some());
}

/// The checks of the receiving hub.
#[tokio::test]
async fn a_call_is_taken_only_as_the_hub_it_names_signed_it() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let good = fake.envelope(&hub, "nobody");
    refused(
        send(&hub, &good, 1).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    assert_eq!(fake.infos(), 1);

    // Another key: refused, and the hub's key is read again, once an hour only.
    for _ in 0..2 {
        refused(
            send(&hub, &good, 2).await,
            StatusCode::FORBIDDEN,
            "bad_stamp",
        );
        assert_eq!(fake.infos(), 2);
    }
    // The junk did not cut the hub off.
    refused(
        send(&hub, &good, 1).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );

    let to = |to: &str| Envelope {
        to: to.into(),
        ..good.clone()
    };
    refused(
        send(&hub, &to("other.example"), 1).await,
        StatusCode::MISDIRECTED_REQUEST,
        "wrong_hub",
    );
    for at in [now() - 700, now() + 700, i64::MIN, i64::MAX] {
        let call = Envelope { at, ..good.clone() };
        refused(
            send(&hub, &call, 1).await,
            StatusCode::BAD_REQUEST,
            "wrong_clock",
        );
    }
    let op = Envelope {
        op: "teleport".into(),
        ..good.clone()
    };
    refused(
        send(&hub, &op, 1).await,
        StatusCode::BAD_REQUEST,
        "unsupported",
    );
    refused(
        send_signed(&hub, br#"{"v":2,"new":true}"#.to_vec(), 1).await,
        StatusCode::BAD_REQUEST,
        "unsupported",
    );
    // In this hub's own name, and as no hub at all.
    for from in [&hub.name, "Not A Hub", "FAKE.example"] {
        let call = Envelope {
            from: from.into(),
            ..good.clone()
        };
        refused(
            send(&hub, &call, 1).await,
            StatusCode::BAD_REQUEST,
            "bad_request",
        );
    }
    // A changed body under the signature of another.
    let mut body = serde_json::to_vec(&good).unwrap();
    body.push(b' ');
    let (status, _) = send_signed(&hub, body, 1).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the raw body is signed");
}

/// Another key at the hub itself stops the exchange both ways until the operator acts.
#[tokio::test]
async fn a_changed_key_stops_the_exchange_until_the_operator_forgets_it() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let address = format!("smiths@{}", fake.name);
    refused(
        lookup(&hub, &phone.token, &address).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    fake.edit(|s| s.seed = 2);
    let call = fake.envelope(&hub, "home");
    refused(
        send(&hub, &call, 2).await,
        StatusCode::FORBIDDEN,
        "bad_stamp",
    );
    for seed in [1, 2] {
        refused(
            send(&hub, &call, seed).await,
            StatusCode::FORBIDDEN,
            "hub_key_changed",
        );
    }
    let calls = fake.calls();
    refused(
        lookup(&hub, &phone.token, &address).await,
        StatusCode::FORBIDDEN,
        "hub_key_changed",
    );
    assert_eq!(fake.calls(), calls, "nothing was sent");
    let report = shelfgauge::hub::status_report(hub.state.hub(), hub._dir.path(), now()).unwrap();
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains(&fake.name) && w.contains("forget-key")),
        "{:?}",
        report.warnings
    );

    let forgotten = hub.state.hub().forget_peer_key(&fake.name, "asked", now());
    assert!(forgotten.unwrap());
    let (status, found) = send(&hub, &call, 2).await;
    assert_eq!(status, StatusCode::OK, "{found}");
}

/// Hubs that are not what the address says, or that misbehave.
#[tokio::test]
async fn a_hub_that_misbehaves_is_unreachable() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let address = format!("smiths@{}", fake.name);
    let unreachable = async |why: &str| {
        let (status, body) = lookup(&hub, &phone.token, &address).await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::FAILED_DEPENDENCY, &json!("peer_unreachable")),
            "{why}"
        );
    };
    fake.edit(|s| s.name = "one.example".into());
    unreachable("another hub's name").await;
    assert_eq!(hub.state.hub().peers().unwrap(), [], "no key is pinned");
    fake.edit(|s| {
        s.name = fake.name.clone();
        s.info = Some(|| {
            (
                StatusCode::FOUND,
                [(header::LOCATION, "http://127.0.0.1:1/")],
            )
                .into_response()
        });
    });
    unreachable("a redirect").await;
    fake.edit(|s| s.info = Some(|| vec![b' '; 300 * 1024].into_response()));
    unreachable("too large an answer").await;
    fake.edit(|s| {
        s.info = None;
        s.answer = (
            StatusCode::OK,
            json!({ "library": "x", "handle": "smiths" }),
        );
    });
    unreachable("not a library").await;
    let id = "00112233445566778899aabbccddeeff";
    fake.edit(|s| {
        s.answer = (
            StatusCode::OK,
            json!({ "library": id, "handle": "browns", "keys": null }),
        );
    });
    unreachable("another library than asked for").await;
    // Its 401 is not the person's: their device would sign out.
    fake.edit(|s| s.answer = (StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })));
    refused(
        lookup(&hub, &phone.token, &address).await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_refused",
    );
    // Its words do not go into this hub's journal.
    fake.edit(|s| s.answer = (StatusCode::FORBIDDEN, json!({ "error": "x".repeat(9999) })));
    refused(
        lookup(&hub, &phone.token, &address).await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_refused",
    );
    // What was sent names nobody.
    let sent = fake.script.lock().unwrap().calls[0].clone();
    assert_eq!(sent["body"], json!({ "handle": "smiths" }));
}

/// A hub that nobody listed as private is not called on a private address, whoever asks.
#[tokio::test]
async fn private_addresses_are_not_called() {
    let fake = Fake::start().await;
    let hub = hub_with(&[], |_| {}).await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    refused(
        lookup(&hub, &phone.token, &format!("smiths@{}", fake.name)).await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_unreachable",
    );
    refused(
        send(&hub, &fake.envelope(&hub, "home"), 1).await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_unreachable",
    );
    assert_eq!(fake.infos(), 0);
}

/// `open`, `listed`, `off` and the operator's rules.
#[tokio::test]
async fn the_operator_says_with_whom_a_hub_exchanges() {
    let fake = Fake::start().await;
    let open = hub_with(&[&fake.name], |_| {}).await;
    let listed = hub_with(&[&fake.name], |c| c.network.exchange = Exchange::Listed).await;
    let off = hub_with(&[&fake.name], |c| c.network.exchange = Exchange::Off).await;

    let rule = |hub: &TestHub, rule| {
        let hub = hub.state.hub();
        assert!(hub.set_peer_rule(&fake.name, rule, "why", now()).unwrap());
    };
    let denied = async |hub: &TestHub| {
        refused(
            send(hub, &fake.envelope(hub, "home"), 1).await,
            StatusCode::FORBIDDEN,
            "hub_denied",
        );
    };
    let taken = async |hub: &TestHub| {
        refused(
            send(hub, &fake.envelope(hub, "home"), 1).await,
            StatusCode::NOT_FOUND,
            "no_such_address",
        );
    };
    taken(&open).await;
    rule(&open, Rule::Deny);
    denied(&open).await;
    denied(&listed).await;
    assert_eq!(fake.infos(), 1, "a hub not allowed is not asked either");
    rule(&listed, Rule::Allow);
    taken(&listed).await;
    rule(&listed, Rule::Deny);
    denied(&listed).await;
    refused(
        send(&off, &fake.envelope(&off, "home"), 1).await,
        StatusCode::FORBIDDEN,
        "no_exchange",
    );
    let (_, info) = off.api(Method::GET, "info", None, None).await;
    assert_eq!(info["network"], Value::Null);

    // Our own people reach no denied hub, and without exchange no other hub at all.
    for (hub, status, code) in [
        (&open, StatusCode::FORBIDDEN, "hub_denied"),
        (&off, StatusCode::BAD_REQUEST, "other_hub"),
    ] {
        let lib = Lib::registered(hub).await;
        let phone = lib.phone(hub).await;
        let address = format!("smiths@{}", fake.name);
        refused(lookup(hub, &phone.token, &address).await, status, code);
    }
    assert_eq!(fake.calls(), 0);
}

/// The day's limits: of a hub, of a person, and of hubs met for the first time.
#[tokio::test]
async fn the_limits_of_the_exchange_hold() {
    let (fake, second) = (Fake::start().await, Fake::start().await);
    let hub = hub_with(&[&fake.name, &second.name], |c| {
        c.network.requests_per_peer_per_day = 2;
        c.network.requests_per_account_per_day = 2;
        c.network.new_peers_per_day = 1;
    })
    .await;
    let limited = |answer| refused(answer, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    let call = fake.envelope(&hub, "nobody");
    // Calls not signed by the hub use nothing of its day.
    send(&hub, &call, 2).await;
    for _ in 0..2 {
        refused(
            send(&hub, &call, 1).await,
            StatusCode::NOT_FOUND,
            "no_such_address",
        );
    }
    limited(send(&hub, &call, 1).await);
    limited(send(&hub, &second.envelope(&hub, "nobody"), 1).await);

    // A hub the operator allowed is no new one.
    let hub_ = hub.state.hub();
    hub_.set_peer_rule(&second.name, Rule::Allow, "known", now())
        .unwrap();
    refused(
        send(&hub, &second.envelope(&hub, "nobody"), 1).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );

    // Strangers used up their new hubs, not those of our own people.
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let address = format!("smiths@{}", second.name);
    for _ in 0..2 {
        refused(
            lookup(&hub, &phone.token, &address).await,
            StatusCode::NOT_FOUND,
            "no_such_address",
        );
    }
    limited(lookup(&hub, &phone.token, &address).await);
}

/// A new library waits out its probation before it reaches other hubs.
#[tokio::test]
async fn a_library_in_probation_reaches_no_other_hub() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |c| c.libraries.probation_days = 14).await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let (status, body) = lookup(&hub, &phone.token, &format!("smiths@{}", fake.name)).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("probation"))
    );
    assert_eq!(fake.infos(), 0);
}

/// A library that uses the hub by another name than the hub's is closed to others: its
/// card is signed for that other name.
#[tokio::test]
async fn a_library_under_another_name_is_closed_to_other_hubs() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |c| c.network.name = "hub.example".into()).await;
    let lib = Lib::registered(&hub).await;
    publish(&lib).await;
    let mut call = fake.envelope(&hub, &lib.hub_library().handle);
    call.to = "hub.example".into();
    refused(
        send(&hub, &call, 1).await,
        StatusCode::FORBIDDEN,
        "no_exchange",
    );
    let report = shelfgauge::hub::status_report(hub.state.hub(), hub._dir.path(), now()).unwrap();
    let named = |w: &String| w.contains("1 libraries use this hub by another name");
    assert!(report.warnings.iter().any(named), "{:?}", report.warnings);
}

/// The key stays the same over restarts, and the seed never leaves the hub.
#[tokio::test]
async fn the_hub_publishes_its_name_and_key() {
    let hub = hub_with(&[], |_| {}).await;
    let (status, info) = hub.api(Method::GET, "info", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["network"]["name"], json!(hub.name));
    assert_eq!(info["network"]["generation"], json!(1));
    let again = shelfgauge::hub::Hub::with_config(hub._dir.path(), HubConfig::default()).unwrap();
    drop(again);
    let (_, later) = hub.api(Method::GET, "info", None, None).await;
    assert_eq!(info["network"], later["network"]);
}

/// The journal never says who called which hub: a first contact and a changed key are
/// noted without the hub's name (the line has the account's number).
#[tokio::test]
async fn the_journal_does_not_say_who_called_which_hub() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let lib = Lib::registered(&hub).await;
    let phone = lib.phone(&hub).await;
    let capture = common::Capture::default();
    let format = shelfgauge::logging::LogFormat::Text;
    let log =
        tracing::dispatcher::set_default(&capture.dispatch("shelfgauge=trace", format, false));
    lookup(&hub, &phone.token, &format!("smiths@{}", fake.name)).await;
    fake.edit(|s| {
        s.seed = 2;
        s.answer = (StatusCode::FORBIDDEN, json!({ "error": "Secret Words" }));
    });
    lookup(&hub, &phone.token, &format!("smiths@{}", fake.name)).await;
    let body = serde_json::to_vec(&fake.envelope(&hub, "home")).unwrap();
    let signature = sign(&SigningKey::from_seed([2; 32]), SignLabel::HubStamp, &body);
    // Through the router here, so that this thread's log sees it.
    use tower::ServiceExt as _;
    let request = axum::http::Request::post(FORWARD_PATH)
        .header(header::HOST, &hub.name)
        .header(SIGNATURE_HEADER, URL_SAFE_NO_PAD.encode(signature))
        .body(axum::body::Body::from(body))
        .unwrap();
    let answer = hub.app.clone().oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    drop(log);
    let text = capture.text();
    assert!(text.contains("the key of a hub is pinned"), "{text}");
    assert!(text.contains("publishes another key"), "{text}");
    for secret in [fake.name.as_str(), "smiths", "Secret Words"] {
        assert!(!text.contains(secret), "{secret} is in the log:\n{text}");
    }
}

/// One person (or one owner of a domain with any number of names) does not use up the
/// day's new hubs for everybody.
#[tokio::test]
async fn nobody_uses_up_the_new_hubs_alone() {
    let fake = Fake::start().await;
    // Ports nobody listens on.
    let gone: Vec<String> = (1..=20).map(|port| format!("127.0.0.1:{port}")).collect();
    let peers: Vec<&str> = (gone.iter().map(String::as_str))
        .chain([fake.name.as_str()])
        .collect();
    let hub = hub_with(&peers, |_| {}).await;
    let one = Lib::registered(&hub).await;
    let phone = one.phone(&hub).await;
    for name in &gone {
        refused(
            lookup(&hub, &phone.token, &format!("smiths@{name}")).await,
            StatusCode::FAILED_DEPENDENCY,
            "peer_unreachable",
        );
    }
    let address = format!("smiths@{}", fake.name);
    refused(
        lookup(&hub, &phone.token, &address).await,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
    );
    let (_, secret, key) = one.invite_someone(&hub, "olga").await;
    let olga = hub.redeem(&secret, &key, "olga").await;
    refused(
        lookup(&hub, &olga.token, &address).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
}

/// A sealed record of generation 1 (the hub reads no more of it).
fn sealed_record() -> String {
    use shelfgauge_core::crypto::SealKey;
    use shelfgauge_core::mailbox::{ACCESS_REQUEST, Envelope, seal};
    let envelope = Envelope {
        kind: ACCESS_REQUEST,
        library: &[1; 16],
        sender: &[2; 16],
        record_id: "any",
        between_hubs: false,
    };
    let key = SealKey::from_seed([3; 32]).public();
    URL_SAFE_NO_PAD.encode(seal(&key, 1, &envelope, b"{}", [4; 32]).unwrap())
}

fn hash_of(token: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

/// A library that takes requests, also of other hubs.
struct Lender {
    lib: Lib,
    id: String,
    token: String,
}

impl Lender {
    async fn on(hub: &TestHub) -> Self {
        let lib = Lib::registered(hub).await;
        let mode = [("action", "mode"), ("mode", "on_request")];
        lib.post("/settings/hub", &mode).await;
        publish(&lib).await;
        let library = lib.hub_library();
        let this = Self {
            id: library.library_id.to_string(),
            token: library.token.as_str().to_owned(),
            lib,
        };
        let (status, _) = this.get(hub, "library/pending?remote=1").await;
        assert_eq!(status, StatusCode::OK);
        this
    }

    async fn get(&self, hub: &TestHub, route: &str) -> (StatusCode, Value) {
        hub.api(Method::GET, route, Some(&self.token), None).await
    }

    async fn post(&self, hub: &TestHub, route: &str, body: Value) -> (StatusCode, Value) {
        hub.api(Method::POST, route, Some(&self.token), Some(body))
            .await
    }

    /// The live records of its mailbox.
    async fn mailbox(&self, hub: &TestHub) -> Vec<Value> {
        let (status, page) = self.get(hub, "library/mailbox?since=0").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let records = page["records"].as_array().unwrap();
        (records.iter().filter(|r| !r["data"].is_null()))
            .cloned()
            .collect()
    }

    /// The hashes `keep` answers for `tokens`, with their expiry.
    async fn keep(&self, hub: &TestHub, tokens: &[&str]) -> Vec<(String, i64)> {
        let hashes: Vec<_> = tokens.iter().map(|t| hash_of(t)).collect();
        let route = "library/reply-tokens/keep";
        let (status, kept) = self.post(hub, route, json!({ "hashes": hashes })).await;
        assert_eq!(status, StatusCode::OK, "{kept}");
        (kept["tokens"].as_array().unwrap().iter())
            .map(|t| {
                let hash = t["hash"].as_str().unwrap().to_owned();
                (hash, t["expires_at"].as_i64().unwrap())
            })
            .collect()
    }

    /// Writes with the reply token `token`.
    async fn reply(&self, hub: &TestHub, token: &str, id: &str) -> (StatusCode, Value) {
        let body = json!({ "id": id, "data": URL_SAFE_NO_PAD.encode(b"answer") });
        hub.api(Method::POST, "reply", Some(token), Some(body))
            .await
    }
}

/// The hub's database.
fn database(hub: &TestHub) -> rusqlite::Connection {
    rusqlite::Connection::open(hub._dir.path().join("hub.sqlite")).unwrap()
}

/// How many reply tokens the hub holds.
fn token_count(hub: &TestHub) -> i64 {
    (database(hub).query_row("SELECT count(*) FROM reply_tokens", [], |r| r.get(0))).unwrap()
}

/// A signed-in person of `hub`.
struct Asker {
    account: String,
    token: String,
}

impl Asker {
    /// `olga` of the library `handle`.
    async fn of(hub: &TestHub, handle: &str) -> Self {
        let (token, account) = outsider(hub, handle, "olga").await;
        Self {
            account: account.to_string(),
            token,
        }
    }

    async fn on(hub: &TestHub) -> Self {
        Self::of(hub, "brothers").await
    }

    async fn post(&self, hub: &TestHub, route: &str, body: Value) -> (StatusCode, Value) {
        hub.api(Method::POST, route, Some(&self.token), Some(body))
            .await
    }

    /// Asks the library `library` of the hub `to` with the reply token `reply`.
    async fn ask(
        &self,
        hub: &TestHub,
        (library, to): (&str, &str),
        id: &str,
        reply: &str,
    ) -> (StatusCode, Value) {
        let body = json!({
            "hub": to, "library": library, "kind": "access_request", "id": id,
            "data": sealed_record(), "reply": hash_of(reply),
        });
        self.post(hub, "mailbox", body).await
    }

    /// What was written into the account with reply tokens and is live.
    async fn inbox(&self, hub: &TestHub) -> usize {
        let records = hub.records(&self.token).await;
        (records
            .iter()
            .filter(|(k, _, d)| k == "inbox" && d.is_some()))
        .count()
    }
}

/// Waits until `done` (a call between hubs nobody waits for).
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..100 {
        if done().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("not done: {what}");
}

/// A request goes into a mailbox of another hub with its sender's stamp, and the answers
/// come back into the account, until either side ends it.
#[tokio::test]
async fn a_request_goes_to_another_hub_and_the_answers_come_back() {
    let (one, two) = two_hubs().await;
    let asker = Asker::on(&one).await;
    let lender = Lender::on(&two).await;
    let there = (lender.id.as_str(), two.name.as_str());
    let (status, first) = asker.ask(&one, there, "r1", "token-1").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert!(first["expires_at"].as_i64().unwrap() > now());

    let records = lender.mailbox(&two).await;
    assert_eq!(records.len(), 1);
    let library: String = database(&one)
        .query_row("SELECT lower(hex(public_id)) FROM libraries", [], |r| {
            r.get(0)
        })
        .unwrap();
    let sender = json!({
        "hub": one.name, "account": asker.account, "library": library,
        "address": "olga.brothers",
    });
    assert_eq!(records[0]["sender"], sender);

    // The first answer may have been lost: the same request again is one request.
    assert_eq!(asker.ask(&one, there, "r1", "token-1").await.1, first);
    assert_eq!(lender.mailbox(&two).await.len(), 1);
    refused(
        asker.ask(&one, there, "r2", "token-2").await,
        StatusCode::CONFLICT,
        "request_open",
    );

    // The answer, the same once more, and its deletion.
    for _ in 0..2 {
        let (status, answer) = lender.reply(&two, "token-1", "a1").await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(asker.inbox(&one).await, 1);
    }
    let gone = json!({ "id": "a1" });
    let (status, deleted) = two
        .api(Method::POST, "reply/delete", Some("token-1"), Some(gone))
        .await;
    assert_eq!(
        (status, &deleted["deleted"]),
        (StatusCode::OK, &json!(true))
    );
    assert_eq!(asker.inbox(&one).await, 0);

    // The library handled the request; sent again it does not wait again.
    let ids = json!({ "ids": ["r1"] });
    lender.post(&two, "library/mailbox/delete", ids).await;
    let (status, again) = asker.ask(&one, there, "r1", "token-1").await;
    assert_eq!((status, &again["handled"]), (StatusCode::OK, &json!(true)));
    assert_eq!(lender.mailbox(&two).await.len(), 0);

    // A grant's token lives on.
    let kept = lender.keep(&two, &["token-1", "token-2"]).await;
    assert_eq!(kept.len(), 1, "the refused request's token is not known");
    assert!(kept[0].1 > first["expires_at"].as_i64().unwrap());

    // The person ends it: their hub tells the other one.
    let hash = json!({ "hash": hash_of("token-1") });
    let (_, revoked) = asker.post(&one, "tokens/revoke", hash).await;
    assert_eq!(revoked["revoked"], true);
    until("the library's hub knows", async || {
        let (_, given) = lender.get(&two, "library/reply-tokens").await;
        given["tokens"] == json!([])
    })
    .await;
    refused(
        lender.reply(&two, "token-1", "a2").await,
        StatusCode::UNAUTHORIZED,
        "unauthorized",
    );

    // Withdrawn, and ended by the library.
    asker.ask(&one, there, "r3", "token-3").await;
    let body = json!({
        "hub": two.name, "library": lender.id, "id": "r3", "reply": hash_of("token-3"),
    });
    let (_, withdrawn) = asker.post(&one, "mailbox/withdraw", body).await;
    assert_eq!(withdrawn["withdrawn"], true);
    assert_eq!(lender.mailbox(&two).await.len(), 0);
    asker.ask(&one, there, "r4", "token-4").await;
    assert_eq!(lender.reply(&two, "token-4", "a1").await.0, StatusCode::OK);
    let hashes = json!({ "hashes": [hash_of("token-4")] });
    let (_, released) = lender
        .post(&two, "library/reply-tokens/release", hashes)
        .await;
    assert_eq!(released["released"], 1);
    let hash = json!({ "hash": hash_of("token-4") });
    until("the person's hub knows", async || token_count(&one) == 0).await;
    let (_, revoked) = asker.post(&one, "tokens/revoke", hash).await;
    assert_eq!(revoked["revoked"], false);
}

/// A library that did not say it reads records of other hubs gets none, and one's own
/// checks come before any call.
#[tokio::test]
async fn an_older_library_takes_no_request_of_another_hub() {
    let (one, two) = two_hubs().await;
    let asker = Asker::on(&one).await;
    let lender = Lender::on(&two).await;
    let there = (lender.id.as_str(), two.name.as_str());
    let older = |takes| {
        let db = database(&two);
        db.execute("UPDATE libraries SET takes_remote = ?1", [takes])
            .unwrap();
    };
    older(0);
    refused(
        asker.ask(&one, there, "r1", "token-1").await,
        StatusCode::FORBIDDEN,
        "closed",
    );
    assert_eq!(token_count(&one), 0);
    older(1);
    let nowhere = "00112233445566778899aabbccddeeff";
    refused(
        asker.ask(&one, (nowhere, &two.name), "r1", "token-1").await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    refused(
        asker
            .ask(&one, (&lender.id, "Not a hub"), "r1", "token-1")
            .await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    // This hub's own name is this hub.
    refused(
        asker
            .ask(&one, (&lender.id, &one.name), "r1", "token-1")
            .await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
}

/// A silent hub ends nobody's token, and one deleted at home does.
#[tokio::test]
async fn a_token_ends_only_when_its_own_hub_says_so() {
    let (one, two) = two_hubs().await;
    let asker = Asker::on(&one).await;
    let lender = Lender::on(&two).await;
    let there = (lender.id.as_str(), two.name.as_str());
    asker.ask(&one, there, "r1", "token-1").await;
    let before = lender.keep(&two, &["token-1"]).await;
    assert_eq!(before.len(), 1);

    // The account's library stops: neither gone nor the library's own trouble.
    let db = database(&one);
    let state = |state: &str| {
        db.execute("UPDATE libraries SET state = ?1", [state])
            .unwrap()
    };
    state("suspended");
    refused(
        lender.reply(&two, "token-1", "a1").await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_refused",
    );
    state("active");
    assert_eq!(lender.reply(&two, "token-1", "a1").await.0, StatusCode::OK);

    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute("DELETE FROM accounts", []).unwrap();
    assert_eq!(lender.keep(&two, &["token-1"]).await, []);
    let (_, given) = lender.get(&two, "library/reply-tokens").await;
    assert_eq!(given["tokens"], json!([]));

    let other = Asker::of(&one, "cousins").await;
    let (status, asked) = other.ask(&one, there, "r2", "token-2").await;
    assert_eq!(status, StatusCode::OK, "{asked}");
    let before = lender.keep(&two, &["token-2"]).await;
    one.stop().await;
    assert_eq!(lender.keep(&two, &["token-2"]).await, before);
    refused(
        lender.reply(&two, "token-2", "a1").await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_unreachable",
    );
    assert_eq!(lender.keep(&two, &["token-2"]).await, before);
}

impl Fake {
    /// A call `op` of this hub to `to`.
    fn call(&self, to: &TestHub, op: &str, body: Value) -> Envelope {
        Envelope {
            op: op.into(),
            body,
            ..self.envelope(to, "x")
        }
    }

    /// A request of the made-up person `account` into the mailbox of `library`.
    fn request(&self, to: &TestHub, library: &str, account: &str, id: &str) -> Envelope {
        let body = json!({
            "library": library, "kind": "access_request", "id": id, "data": sealed_record(),
            "reply": hash_of(id),
            "sender": { "account": account, "library": "ab".repeat(16), "address": "eve.far" },
        });
        self.call(to, "mailbox", body)
    }
}

/// What a hostile hub sends reaches neither others' tokens nor others' people, whatever
/// ids it claims, and fills only its part of a mailbox.
#[tokio::test]
async fn a_hub_speaks_only_for_its_own_people() {
    let fake = Fake::start().await;
    let fourth = 4 * 200;
    let hub = hub_with(&[&fake.name], |c| {
        c.lending.max_mailbox_bytes = fourth;
        c.lending.access_requests_per_day = 2;
    })
    .await;
    let lender = Lender::on(&hub).await;
    let local = Asker::on(&hub).await;
    let body = json!({
        "library": lender.id, "kind": "access_request", "id": "mine",
        "data": sealed_record(), "reply": hash_of("token-local"),
    });
    let (status, asked) = local.post(&hub, "mailbox", body).await;
    assert_eq!(status, StatusCode::OK, "{asked}");

    // In the name of a local person's id: another person, with a request of their own.
    let (status, taken) = send(
        &hub,
        &fake.request(&hub, &lender.id, &local.account, "f1"),
        1,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    let senders: Vec<_> = (lender.mailbox(&hub).await.iter())
        .map(|r| (r["sender"]["account"].clone(), r["sender"]["hub"].clone()))
        .collect();
    let account = json!(local.account);
    assert_eq!(
        senders,
        [
            (account.clone(), Value::Null),
            (account.clone(), json!(fake.name))
        ]
    );
    // Neither withdraws the other's.
    let withdraw = json!({ "library": lender.id, "id": "mine", "account": local.account });
    let (_, answer) = send(&hub, &fake.call(&hub, "withdraw", withdraw), 1).await;
    assert_eq!(answer["withdrawn"], false);
    // A local person's record id is taken.
    refused(
        send(
            &hub,
            &fake.request(&hub, &lender.id, &"cd".repeat(16), "mine"),
            1,
        )
        .await,
        StatusCode::CONFLICT,
        "record_id_used",
    );

    // Blocked is the person of that hub, not the one here.
    let route = format!("library/blocks/{}?hub={}", local.account, fake.name);
    let (status, _) = hub
        .api(Method::PUT, &route, Some(&lender.token), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let left = lender.mailbox(&hub).await;
    assert_eq!((left.len(), &left[0]["id"]), (1, &json!("mine")));
    let (_, blocks) = lender.get(&hub, "library/blocks").await;
    assert_eq!(blocks["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(blocks["blocks"][0]["hub"], fake.name);
    assert_eq!(blocks["blocks"][0]["address"], "eve.far");
    refused(
        send(
            &hub,
            &fake.request(&hub, &lender.id, &local.account, "f2"),
            1,
        )
        .await,
        StatusCode::FORBIDDEN,
        "blocked",
    );
    let (status, _) = hub
        .api(Method::DELETE, &route, Some(&lender.token), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = hub
        .api(Method::DELETE, &route, Some(&lender.token), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The day of that person, not of their hub.
    let of = |account: &str, id: &str| fake.request(&hub, &lender.id, account, id);
    assert_eq!(
        send(&hub, &of(&local.account, "f3"), 1).await.0,
        StatusCode::OK
    );
    refused(
        send(&hub, &of(&local.account, "f4"), 1).await,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
    );
    // A quarter of the mailbox for all people it can invent.
    let mut kept = 1;
    let full = loop {
        let answer = send(&hub, &of(&format!("{kept:032x}"), &format!("g{kept}")), 1).await;
        if answer.0 != StatusCode::OK {
            break answer;
        }
        kept += 1;
    };
    refused(full, StatusCode::PAYLOAD_TOO_LARGE, "mailbox_full");
    assert!(kept < 5, "{kept}");

    // The tokens of others: a local one, and one it guesses to be its library's.
    let library = "ab".repeat(16);
    for token in ["token-local", "nothing"] {
        let body = json!({
            "library": library, "hash": hash_of(token), "id": "x",
            "data": URL_SAFE_NO_PAD.encode(b"x"),
        });
        refused(
            send(&hub, &fake.call(&hub, "reply", body), 1).await,
            StatusCode::GONE,
            "token_gone",
        );
    }
    let tokens = json!({ "library": library, "hashes": [hash_of("token-local")] });
    let (_, kept) = send(&hub, &fake.call(&hub, "keep", tokens.clone()), 1).await;
    assert_eq!(kept["tokens"], json!([]));
    send(&hub, &fake.call(&hub, "release", tokens), 1).await;
    let revoke = json!({ "hash": hash_of("token-local") });
    send(&hub, &fake.call(&hub, "revoke", revoke), 1).await;
    assert_eq!(lender.keep(&hub, &["token-local"]).await.len(), 1);

    // Stamps that are none.
    for (field, value) in [
        ("account", "zz"),
        ("library", ""),
        ("address", "Eve.far"),
        ("address", "eve.far@else.example"),
        ("address", "far"),
    ] {
        let mut call = of(&"ef".repeat(16), "h1");
        call.body["sender"][field] = json!(value);
        refused(
            send(&hub, &call, 1).await,
            StatusCode::BAD_REQUEST,
            "bad_request",
        );
    }
    let mut letter = of(&"ef".repeat(16), "h2");
    letter.body["kind"] = json!("letter");
    refused(
        send(&hub, &letter, 1).await,
        StatusCode::BAD_REQUEST,
        "unsupported",
    );
}

/// The person's token stays while it is unknown whether the request arrived, goes with a
/// refusal, and serves only the hub and library it was given to.
#[tokio::test]
async fn a_token_waits_for_a_lost_answer_and_serves_one_library() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let asker = Asker::on(&hub).await;
    let library = "ab".repeat(16);
    let there = (library.as_str(), fake.name.as_str());
    let tokens = || token_count(&hub);

    let refusal = |status, code: &str| {
        let answer = (status, json!({ "error": code }));
        fake.edit(|s| s.answer = answer);
    };
    refusal(StatusCode::FORBIDDEN, "closed");
    refused(
        asker.ask(&hub, there, "r1", "token-1").await,
        StatusCode::FORBIDDEN,
        "closed",
    );
    assert_eq!(tokens(), 0);
    refusal(StatusCode::BAD_GATEWAY, "x");
    refused(
        asker.ask(&hub, there, "r1", "token-1").await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_unreachable",
    );
    assert_eq!(tokens(), 1, "it may have arrived");
    // A refusal of the second try says nothing of the first.
    refusal(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    asker.ask(&hub, there, "r1", "token-1").await;
    assert_eq!(tokens(), 1);
    // A 401 of another hub is never the person's.
    refusal(StatusCode::UNAUTHORIZED, "unauthorized");
    let (status, _) = asker.ask(&hub, there, "r1", "token-1").await;
    assert_eq!(status, StatusCode::FAILED_DEPENDENCY);

    let reply = |library: &str| {
        let body = json!({
            "library": library, "hash": hash_of("token-1"), "id": "a1",
            "data": URL_SAFE_NO_PAD.encode(b"x"),
        });
        fake.call(&hub, "reply", body)
    };
    refused(
        send(&hub, &reply(&"cd".repeat(16)), 1).await,
        StatusCode::GONE,
        "token_gone",
    );
    let (status, answer) = send(&hub, &reply(&library), 1).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(asker.inbox(&hub).await, 1);

    // Another hub with the same library id and token.
    let other = Fake::start().await;
    let db = database(&hub);
    db.execute("UPDATE peers SET name = ?1", [&other.name])
        .unwrap();
    db.execute(
        "INSERT INTO peers (name, public) VALUES (?1, ?2)",
        rusqlite::params![
            fake.name,
            SigningKey::from_seed([1; 32]).public().as_slice()
        ],
    )
    .unwrap();
    refused(
        send(&hub, &reply(&library), 1).await,
        StatusCode::GONE,
        "token_gone",
    );
}

/// A library finds a library of another hub by its address, once its software says it
/// keeps the hub with the id.
#[tokio::test]
async fn a_library_looks_up_a_library_of_another_hub() {
    let (one, two) = two_hubs().await;
    let asker = Lender::on(&one).await;
    let found = Lender::on(&two).await;
    let handle = found.lib.hub_library().handle;
    let address = format!("{handle}@{}", two.name);
    refused(
        (asker.post(&one, "library/lookup", json!({ "address": address }))).await,
        StatusCode::BAD_REQUEST,
        "other_hub",
    );
    let body = json!({ "address": address, "remote": true });
    let (status, answer) = asker.post(&one, "library/lookup", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer,
        json!({ "library": found.id, "handle": handle, "hub": two.name })
    );
}

/// A person of one hub who asks a library of another one, sealing as the reader will
/// (V3 Phase 58.1): bound to the network ids of both.
struct Reader {
    asker: Asker,
    one_time: SealKey,
    reply: String,
    id: String,
    /// The library: its hub, its id there, the public key and generation of its mailbox.
    hub: String,
    library: AccountId,
    keys: ([u8; 32], u32),
    /// The library's mail key.
    mail_key: [u8; 32],
    /// Both network ids.
    ends: ([u8; 16], [u8; 16]),
}

impl Reader {
    async fn new(own: &TestHub, asker: Asker, lib: &Lib, hub: &TestHub, id: &str) -> Self {
        let address = format!("{}@{}", lib.hub_library().handle, hub.name);
        let (status, found) = lookup(own, &asker.token, &address).await;
        assert_eq!(status, StatusCode::OK, "{found}");
        let found: Found = serde_json::from_value(found).unwrap();
        let keys = found.keys.unwrap();
        let library: AccountId = found.library.parse().unwrap();
        let account: AccountId = asker.account.parse().unwrap();
        let (mut seed, mut reply) = ([0u8; 32], [0u8; 32]);
        getrandom::fill(&mut seed).unwrap();
        getrandom::fill(&mut reply).unwrap();
        Self {
            one_time: SealKey::from_seed(seed),
            reply: token_text(&reply),
            id: id.to_owned(),
            hub: hub.name.clone(),
            library,
            keys: (keys.seal.0, keys.generation),
            mail_key: keys.mail.0,
            ends: (
                network_id(&hub.name, library.as_bytes()),
                network_id(&own.name, account.as_bytes()),
            ),
            asker,
        }
    }

    /// Their next request, with keys of its own.
    fn again(self, id: &str) -> Self {
        let (mut seed, mut reply) = ([0u8; 32], [0u8; 32]);
        getrandom::fill(&mut seed).unwrap();
        getrandom::fill(&mut reply).unwrap();
        Self {
            one_time: SealKey::from_seed(seed),
            reply: token_text(&reply),
            id: id.to_owned(),
            ..self
        }
    }

    fn binding<'a>(&'a self, id: &'a str) -> Binding<'a> {
        Binding {
            library: &self.ends.0,
            requester: &self.ends.1,
            request_id: id,
            between_hubs: true,
        }
    }

    async fn write(&self, own: &TestHub, kind: &str, id: &str, data: Vec<u8>) -> Value {
        let mut body = json!({
            "hub": self.hub, "library": self.library.to_string(), "kind": kind, "id": id,
            "data": URL_SAFE_NO_PAD.encode(data),
        });
        if kind == "access_request" {
            body["reply"] = json!(URL_SAFE_NO_PAD.encode(token_hash(&self.reply)));
        }
        let (status, answer) = self.asker.post(own, "mailbox", body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    /// The request for the catalog, sealed to `binding`.
    fn request(&self, binding: &Binding<'_>) -> Vec<u8> {
        let request = Request::new(&self.one_time.public(), &self.reply, "Olga", None);
        seal_request(&self.keys.0, self.keys.1, binding, &request, [9; 32]).unwrap()
    }

    async fn ask(&self, own: &TestHub) -> Value {
        let data = self.request(&self.binding(&self.id));
        self.write(own, "access_request", &self.id, data).await
    }

    async fn ask_book(&self, own: &TestHub, book: &str, id: &str) {
        let request = BookRequest {
            book: book.to_owned(),
            at: now(),
        };
        let binding = self.binding(id);
        let data = seal_book_request(&self.keys.0, self.keys.1, &binding, &request, [8; 32]);
        self.write(own, "book_request", id, data.unwrap()).await;
    }

    async fn inbox(&self, own: &TestHub) -> Vec<Vec<u8>> {
        (own.records(&self.asker.token).await.into_iter())
            .filter(|(kind, _, _)| kind == "inbox")
            .filter_map(|(_, _, data)| data)
            .collect()
    }

    async fn grant(&self, own: &TestHub) -> Option<Grant> {
        (self.inbox(own).await.iter())
            .find_map(|d| open_answer(&self.one_time, &self.binding(&self.id), d).ok())
            .and_then(|a| a.grant)
    }

    async fn messages(&self, own: &TestHub, key: &[u8; 32]) -> Vec<Message> {
        let binding = self.binding("");
        let mut list: Vec<Message> = (self.inbox(own).await.iter())
            .filter_map(|d| open_message(key, &binding.ends(), d).ok())
            .collect();
        list.sort_by_key(|m| m.n);
        list
    }
}

/// The letter of the end of an access is off by default.
fn writes_of_removals(lib: &Lib) {
    use shelfgauge::hub_client::auto_letters::{Event, save};
    let event = Event::Removed;
    save(&lib.userdata.lock(), event, true, event.default_text()).unwrap();
}

async fn round(lib: &Lib) {
    assert!(shelfgauge::web::hub_sync::round_once(&lib.state).await);
}

/// The library takes requests; with `automatic` it gives its catalog to who asks.
async fn takes_requests(lib: &Lib, automatic: bool) {
    let mode = if automatic { "automatic" } else { "on_request" };
    let form = [
        ("action", "mode"),
        ("mode", mode),
        ("trusted_cap", "50"),
        ("others_cap", "50"),
    ];
    let saved = lib.post("/settings/hub", &form).await;
    assert_eq!(saved.location(), "/settings/hub?done=mode");
    round(lib).await;
    // The hub hears with it that the library opens records of other hubs.
    round(lib).await;
}

async fn on_page(lib: &Lib, form: &[(&str, &str)], done: &str) {
    let reply = lib.post("/dashboard/readers", form).await;
    assert_eq!(
        reply.location(),
        format!("/dashboard/readers?done={done}"),
        "{}",
        reply.body
    );
}

/// The whole way between two hubs: a request, the grant, the catalog, a book, the end of
/// the access; nothing the library keeps is keyed by the id the other hub gave.
#[tokio::test]
async fn a_person_of_another_hub_reads_the_catalog_and_a_book() {
    let (one, two) = two_hubs_with(|c| c.lending.outsiders = true).await;
    let lib = showcase_library(&two).await;
    round(&lib).await;
    open_folder(&lib, "sf", true).await;
    let scope = [("path", "sf"), ("open", "1"), ("scope", "audience")];
    lib.post("/showcase", &scope).await;
    let sharing = [("action", "sharing"), ("enabled", "on")];
    lib.post("/settings/hub", &sharing).await;
    takes_requests(&lib, true).await;

    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    let olga_key = MailUser::with_key(&one, &olga.asker, 1).await;
    olga.ask(&one).await;
    round(&lib).await;
    // Automatic is for the library's own hub.
    let waiting = access::waiting(&lib.userdata.lock(), now()).unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].decision, None);
    assert_eq!(waiting[0].account.as_bytes(), &olga.ends.1);
    assert_eq!(waiting[0].address, format!("olga.brothers@{}", one.name));
    let page = lib.get("/dashboard/readers").await.body;
    assert!(page.contains(&format!("&lt;olga.brothers@{}&gt;", one.name)));
    assert!(page.contains(&format!("Trust brothers@{}", one.name)));
    let tell_more = [("action", "tell-more"), ("request", "o1")];
    on_page(&lib, &tell_more, "asked-more").await;
    round(&lib).await;
    let library = MailParty::library(&two, &olga);
    let told = olga_key.letters_from(&one, &library).await;
    // That the request came, and the question; both by a program.
    assert_eq!(told.len(), 2);
    assert!(told.iter().all(|l| l.auto && !l.by_person));

    on_page(&lib, &[("action", "allow"), ("request", "o1")], "decided").await;
    round(&lib).await;
    let grant = olga.grant(&one).await.expect("a grant");
    round(&lib).await;
    let (_, _, entries) =
        read_audience(&two, &olga.library, &grant.read_token, &grant.audience).await;
    let alpha = entries.iter().find(|e| e.title == "Alpha").unwrap();
    // Sent again after it was handled, it does not wait again.
    assert_eq!(olga.ask(&one).await["handled"], true);

    olga.ask_book(&one, &alpha.id.to_string(), "b1").await;
    round(&lib).await;
    let key = grant.key().unwrap();
    let messages = olga.messages(&one, &key).await;
    let lent = messages.iter().find_map(Message::as_lent_book).unwrap();
    assert_eq!(lent.title, "Alpha");
    let (status, _) = two
        .lent_blob(&grant.read_token, &lent.publication, "manifest")
        .await;
    assert_eq!(status, StatusCode::OK);

    // A changed audience key reaches them, and the end of the access.
    writes_of_removals(&lib);
    audience::request_change(&lib.userdata.lock()).unwrap();
    round(&lib).await;
    let messages = olga.messages(&one, &key).await;
    assert_eq!(messages.last().unwrap().audience().unwrap().key_id, 2);
    let account = waiting[0].account.to_string();
    on_page(
        &lib,
        &[("action", "remove"), ("account", &account)],
        "removed",
    )
    .await;
    round(&lib).await;
    let messages = olga.messages(&one, &key).await;
    assert_eq!(messages.last().unwrap().kind, REMOVED);
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
    let (status, _) = two.audience_blob(&grant.read_token, "index").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let refused: i64 = lib.value("SELECT count(*) FROM hub_letters WHERE error IS NOT NULL");
    assert_eq!(refused, 0);
    let events: String = lib
        .value("SELECT group_concat(event, ' ') FROM (SELECT event FROM hub_letters ORDER BY id)");
    assert!(
        events.contains("granted") && events.ends_with("removed"),
        "{events}"
    );
    let letters: i64 = lib.value("SELECT count(*) FROM hub_letters WHERE sent_at IS NOT NULL");
    let got = olga_key.letters_from(&one, &library).await;
    assert_eq!(got.len() as i64, letters);
}

/// A library of another hub is trusted by its address, and only it: not one of another
/// hub, or of this one, with the same id; a block and an unblock name the hub.
#[tokio::test]
async fn trust_and_blocks_hold_for_one_hub_only() {
    let (one, two) = two_hubs().await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    // The trusted library publishes no card: its handle and id are enough.
    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    let address = format!("brothers@{}", one.name);
    let trust = [
        ("action", "trust-address"),
        ("address", address.as_str()),
        ("level", "catalog"),
    ];
    on_page(&lib, &trust, "trusted").await;
    let trusted = access::trusted(&lib.userdata.lock()).unwrap();
    assert_eq!(trusted[0].handle, address);
    let raw: String = database(&one)
        .query_row(
            "SELECT lower(hex(public_id)) FROM libraries WHERE handle = 'brothers'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(trusted[0].library.to_string(), raw);

    // On the library's own hub, a library with the id of the trusted one.
    let (token, eve) = outsider(&two, "twins", "eve").await;
    let twins = format!("UPDATE libraries SET public_id = x'{raw}' WHERE handle = 'twins'");
    database(&two).execute(&twins, []).unwrap();
    ask_within(&two, &lib, &olga, (&token, eve), "e1").await;
    let (_, pulled) = two
        .api(
            Method::GET,
            "library/mailbox",
            Some(lib.hub_library().token.as_str()),
            None,
        )
        .await;
    assert_eq!(pulled["records"][0]["sender"]["library"], json!(raw));
    round(&lib).await;
    let waiting = || access::waiting(&lib.userdata.lock(), now()).unwrap();
    assert_eq!((waiting()[0].account, waiting()[0].trusted), (eve, false));
    assert_eq!(waiting()[0].decision, None, "the claimed id is not trusted");
    on_page(&lib, &[("action", "decline"), ("request", "e1")], "decided").await;

    olga.ask(&one).await;
    round(&lib).await;
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    assert_eq!(
        (grants[0].origin, grants[0].books),
        (access::Origin::Trusted, false)
    );
    assert!(olga.grant(&one).await.is_some());

    // Sealed as if within one hub: it does not open, and goes.
    let ivan = Reader::new(&one, Asker::of(&one, "cousins").await, &lib, &two, "i1").await;
    let within = Binding {
        between_hubs: false,
        ..ivan.binding("i1")
    };
    let data = ivan.request(&within);
    ivan.write(&one, "access_request", "i1", data).await;
    round(&lib).await;
    assert!(waiting().is_empty());

    let ivan = ivan.again("i2");
    ivan.ask(&one).await;
    round(&lib).await;
    let account = waiting()[0].account.to_string();
    on_page(&lib, &[("action", "block"), ("request", "i2")], "decided").await;
    round(&lib).await;
    let body = json!({
        "hub": two.name, "library": ivan.library.to_string(), "kind": "access_request",
        "id": "i3", "data": sealed_record(), "reply": hash_of("token-i"),
    });
    refused(
        ivan.asker.post(&one, "mailbox", body).await,
        StatusCode::FORBIDDEN,
        "blocked",
    );
    on_page(
        &lib,
        &[("action", "unblock"), ("account", &account)],
        "unblocked",
    )
    .await;
    round(&lib).await;
    let again = ivan.again("i4");
    again.ask(&one).await;
    round(&lib).await;
    assert!(waiting()[0].turned_away, "waits for an admin");
}

/// While the other hub is silent its people wait, and nobody else; an account deleted
/// there ends the grant.
#[tokio::test]
async fn a_silent_or_forgetful_hub_and_its_people() {
    let (one, two) = two_hubs().await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    olga.ask(&one).await;
    let ivan = Reader::new(&one, Asker::of(&one, "cousins").await, &lib, &two, "i1").await;
    ivan.ask(&one).await;
    round(&lib).await;
    on_page(&lib, &[("action", "allow"), ("request", "o1")], "decided").await;
    round(&lib).await;
    assert!(olga.grant(&one).await.is_some());

    // The other hub deletes the account: the look every few days finds it.
    let db = database(&one);
    db.pragma_update(None, "foreign_keys", true).unwrap();
    let gone = "DELETE FROM accounts WHERE library_id =
                  (SELECT id FROM libraries WHERE handle = 'brothers')";
    assert_eq!(db.execute(gone, []).unwrap(), 1);
    let count = || access::grants(&lib.userdata.lock()).unwrap().len();
    lib.sql("UPDATE hub_library SET reconciled_at = 0");
    round(&lib).await;
    assert_eq!(count(), 1, "looked at a moment ago");
    lib.sql("UPDATE hub_grants SET kept_at = kept_at - 4 * 86400");
    for _ in 0..2 {
        lib.sql("UPDATE hub_library SET reconciled_at = 0");
        round(&lib).await;
    }
    assert_eq!(count(), 0);

    one.stop().await;
    on_page(&lib, &[("action", "allow"), ("request", "i1")], "decided").await;
    round(&lib).await;
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    assert_eq!(grants[0].state, "allowing");
    let waits: String = lib.value("SELECT who FROM hub_waits");
    assert_eq!(waits, one.name);
    round(&lib).await;
    let tries: i64 = lib.value("SELECT tries FROM hub_waits");
    assert_eq!(tries, 1, "not asked again at once");
}

/// `person` of the library's own hub asks it, with the keys that `found` looked up.
async fn ask_within(
    hub: &TestHub,
    lib: &Lib,
    found: &Reader,
    (token, account): (&str, AccountId),
    id: &str,
) {
    let library = lib.hub_library().library_id;
    let binding = Binding {
        library: library.as_bytes(),
        requester: account.as_bytes(),
        request_id: id,
        between_hubs: false,
    };
    let reply = token_text(&[7; 32]);
    let request = Request::new(&SealKey::from_seed([5; 32]).public(), &reply, "Eve", None);
    let data = seal_request(&found.keys.0, found.keys.1, &binding, &request, [6; 32]).unwrap();
    let body = json!({
        "library": library.to_string(), "kind": "access_request", "id": id,
        "data": URL_SAFE_NO_PAD.encode(data), "reply": hash_of(&reply),
    });
    let (status, answer) = hub
        .api(Method::POST, "mailbox", Some(token), Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

async fn trust_brothers(lib: &Lib, hub: &TestHub) {
    let address = format!("brothers@{}", hub.name);
    let form = [
        ("action", "trust-address"),
        ("address", address.as_str()),
        ("level", "catalog"),
    ];
    on_page(lib, &form, "trusted").await;
}

async fn read_tokens(hub: &TestHub, lib: &Lib) -> Value {
    let token = lib.hub_library().token;
    let (_, tokens) = hub
        .api(
            Method::GET,
            "library/read-tokens",
            Some(token.as_str()),
            None,
        )
        .await;
    tokens["hashes"].clone()
}

/// Access whose answer another hub holds up is taken back at once: by the end of the trust,
/// Remove access and Decline; a Decline holds for the next request too.
#[tokio::test]
async fn access_on_its_way_to_a_silent_hub_can_be_taken_back() {
    let (one, two) = two_hubs().await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let exchange = |rule| {
        let hub = two.state.hub();
        hub.set_peer_rule(&one.name, rule, "test", now()).unwrap();
        lib.sql("DELETE FROM hub_waits");
    };
    let states = || {
        (access::grants(&lib.userdata.lock()).unwrap().into_iter())
            .map(|g| g.state)
            .collect::<Vec<_>>()
    };
    let mut olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o0").await;
    trust_brothers(&lib, &one).await;
    for (n, way) in ["trust", "remove", "decline"].into_iter().enumerate() {
        olga = olga.again(&format!("o{}", n + 1));
        lib.sql("DELETE FROM hub_removed");
        olga.ask(&one).await;
        exchange(Rule::Deny);
        round(&lib).await;
        assert_eq!(states(), ["allowing"], "{way}");
        assert_ne!(read_tokens(&two, &lib).await, json!([]), "{way}");
        let account = access::grants(&lib.userdata.lock()).unwrap()[0].account;
        let account = account.to_string();
        let trusted = access::trusted(&lib.userdata.lock()).unwrap()[0].library;
        let trusted = trusted.to_string();
        match way {
            "trust" => {
                let form = [
                    ("action", "trust-end"),
                    ("library", trusted.as_str()),
                    ("existing", "on"),
                ];
                on_page(&lib, &form, "untrusted-removed").await;
            }
            "remove" => {
                on_page(
                    &lib,
                    &[("action", "remove"), ("account", &account)],
                    "removed",
                )
                .await;
            }
            _ => {
                on_page(
                    &lib,
                    &[("action", "decline"), ("request", &olga.id)],
                    "decided",
                )
                .await;
            }
        }
        round(&lib).await;
        assert!(states().is_empty(), "{way}");
        assert_eq!(read_tokens(&two, &lib).await, json!([]), "{way}");

        // Their hub is back: declined, and the next request waits for an admin.
        exchange(Rule::Allow);
        round(&lib).await;
        assert!(olga.grant(&one).await.is_none(), "{way}");
        let answers = olga.inbox(&one).await;
        let binding = olga.binding(&olga.id);
        let declined = (answers.iter())
            .filter_map(|d| open_answer(&olga.one_time, &binding, d).ok())
            .any(|a| a.answer == shelfgauge_core::access::DECLINED);
        assert!(declined, "{way}");
        if way == "trust" {
            trust_brothers(&lib, &one).await;
        }
        olga = olga.again(&format!("again{n}"));
        olga.ask(&one).await;
        round(&lib).await;
        let waiting = access::waiting(&lib.userdata.lock(), now()).unwrap();
        assert_eq!((waiting.len(), waiting[0].decision), (1, None), "{way}");
        assert!(waiting[0].turned_away, "{way}");
        on_page(
            &lib,
            &[("action", "decline"), ("request", &olga.id)],
            "decided",
        )
        .await;
        round(&lib).await;
    }
}

/// A Decline that never reached the person holds all the same.
#[tokio::test]
async fn a_decline_their_hub_refused_still_holds() {
    let (one, two) = two_hubs().await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    olga.ask(&one).await;
    round(&lib).await;
    trust_brothers(&lib, &one).await;
    let wait = format!(
        "INSERT INTO hub_waits VALUES ('{}', 1, {})",
        one.name,
        now() + 5000
    );
    lib.sql(&wait);
    on_page(&lib, &[("action", "decline"), ("request", "o1")], "decided").await;
    round(&lib).await;
    let body = json!({
        "hub": two.name, "library": olga.library.to_string(), "id": "o1",
        "reply": hash_of(&olga.reply),
    });
    let (status, answer) = olga.asker.post(&one, "mailbox/withdraw", body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    round(&lib).await;
    let olga = olga.again("o2");
    olga.ask(&one).await;
    round(&lib).await;
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
    // The new request also says that their hub is there again.
    let waits: i64 = lib.value("SELECT count(*) FROM hub_waits");
    assert_eq!(waits, 0);
}

/// The tries to reach a silent hub use up the token's writes of the day: the others are
/// answered all the same.
#[tokio::test]
async fn a_used_up_reply_token_holds_up_one_person() {
    let (one, two) = two_hubs_with(|c| c.lending.reply_writes_per_day = 2).await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    olga.ask(&one).await;
    round(&lib).await;
    let (token, eve) = outsider(&two, "twins", "eve").await;
    ask_within(&two, &lib, &olga, (&token, eve), "z1").await;
    round(&lib).await;
    one.stop().await;
    on_page(&lib, &[("action", "allow"), ("request", "o1")], "decided").await;
    for _ in 0..3 {
        lib.sql("DELETE FROM hub_waits");
        round(&lib).await;
    }
    let who: String = lib.value("SELECT who FROM hub_waits");
    assert_ne!(who, one.name, "the third try got no further than our hub");
    lib.sql("DELETE FROM hub_waits");
    on_page(&lib, &[("action", "allow"), ("request", "z1")], "decided").await;
    round(&lib).await;
    let grants = access::grants(&lib.userdata.lock()).unwrap();
    let state = |id: AccountId| grants.iter().find(|g| g.account == id).unwrap();
    assert_eq!(state(eve).state, "granted");
}

/// The look whether the tokens of a hub are there is one call to it, not one per person;
/// a silent hub ends nothing, and a book request to it waits.
#[tokio::test]
async fn a_silent_hub_is_asked_once_for_all_its_people() {
    let (one, two) = two_hubs_with(|c| c.lending.outsiders = true).await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let mut people = Vec::new();
    for (id, handle) in [("r1", "brothers"), ("r2", "cousins"), ("r3", "uncles")] {
        let reader = Reader::new(&one, Asker::of(&one, handle).await, &lib, &two, id).await;
        reader.ask(&one).await;
        round(&lib).await;
        on_page(&lib, &[("action", "allow"), ("request", id)], "decided").await;
        round(&lib).await;
        people.push(reader);
    }
    people[0].ask_book(&one, &"ab".repeat(16), "b1").await;
    one.stop().await;
    lib.sql("UPDATE hub_grants SET kept_at = kept_at - 4 * 86400");
    let sent = || {
        database(&two)
            .query_row("SELECT sum(sent) FROM peers", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = sent();
    lib.sql("UPDATE hub_library SET reconciled_at = 0");
    round(&lib).await;
    assert_eq!(sent() - before, 2, "one look at three tokens, one receipt");
    assert_eq!(access::grants(&lib.userdata.lock()).unwrap().len(), 3);
    let books = "SELECT count(*) FROM hub_mailbox WHERE kind = 'book_request'";
    assert_eq!(lib.value::<i64>(books), 1);
    // Removed without a word to them.
    let account = access::grants(&lib.userdata.lock()).unwrap()[0].account;
    access::remove_access(&lib.userdata.lock(), &account).unwrap();
    round(&lib).await;
    assert_eq!(access::grants(&lib.userdata.lock()).unwrap().len(), 2);
    assert_eq!(read_tokens(&two, &lib).await.as_array().unwrap().len(), 2);
}

/// A party of letters between hubs: its hub and its id there.
#[derive(Clone)]
struct MailParty {
    hub: String,
    id: AccountId,
    key: [u8; 32],
}

impl MailParty {
    fn network_id(&self) -> [u8; 16] {
        network_id(&self.hub, self.id.as_bytes())
    }

    /// The library that `asker` looked up on the hub `hub`.
    fn library(hub: &TestHub, asker: &Reader) -> Self {
        let (key, id) = (asker.mail_key, asker.library);
        let hub = hub.name.clone();
        Self { hub, id, key }
    }
}

/// A person with a mail key, sealing and opening letters as the reader will.
struct MailUser {
    token: String,
    party: MailParty,
    seed: u8,
}

impl MailUser {
    /// `asker` of `hub`, with the mail key of the personal key `[seed; 32]`.
    async fn with_key(hub: &TestHub, asker: &Asker, seed: u8) -> Self {
        let this = Self {
            token: asker.token.clone(),
            party: MailParty {
                hub: hub.name.clone(),
                id: asker.account.parse().unwrap(),
                key: mail_key(&[seed; 32]).public(),
            },
            seed,
        };
        this.put_key(hub, 1).await;
        this
    }

    async fn put_key(&self, hub: &TestHub, generation: u32) {
        let public = URL_SAFE_NO_PAD.encode(mail_key(&[self.seed; 32]).public());
        let body = json!({ "generation": generation, "public": public });
        let (status, answer) = hub
            .api(Method::PUT, "mail/key", Some(&self.token), Some(body))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    }

    async fn post(&self, hub: &TestHub, route: &str, body: Value) -> (StatusCode, Value) {
        hub.api(Method::POST, route, Some(&self.token), Some(body))
            .await
    }

    /// Takes letters from those they allow.
    async fn contacts(&self, hub: &TestHub) {
        let body = json!({ "mail_from": "contacts" });
        let (status, _) = hub
            .api(Method::PUT, "mail/settings", Some(&self.token), Some(body))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    async fn settings(&self, hub: &TestHub) -> Value {
        hub.api(Method::GET, "mail/settings", Some(&self.token), None)
            .await
            .1
    }

    /// The body that names `other` for allow, block and their ends.
    fn about(other: &MailUser) -> Value {
        json!({ "account": other.party.id.to_string(), "hub": other.party.hub })
    }

    async fn rule(&self, hub: &TestHub, route: &str, other: &MailUser) {
        let (status, answer) = self.post(hub, route, Self::about(other)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{route}: {answer}");
    }

    /// The body of a letter to `to` of another hub, sealed to its key of generation 1.
    fn letter(&self, to: &MailParty, library: bool, id: &str) -> Value {
        let (from, recipient) = (self.party.network_id(), to.network_id());
        let envelope = mail::Envelope {
            sender: &from,
            recipient: &recipient,
            between_hubs: true,
        };
        let letter: Letter = serde_json::from_value(json!({
            "id": id, "at": now(), "from": { "name": "Olga" }, "text": format!("letter {id}"),
        }))
        .unwrap();
        let key = mail_key(&[self.seed; 32]);
        let data = mail::seal(&key, &to.key, 1, &envelope, &letter, [3; 32]).unwrap();
        json!({
            "to": to.id.to_string(), "library": library, "id": id, "generation": 1,
            "from_generation": 1, "data": URL_SAFE_NO_PAD.encode(data), "hub": to.hub,
        })
    }

    async fn write(&self, hub: &TestHub, to: &MailParty, id: &str) -> (StatusCode, Value) {
        self.post(hub, "mail", self.letter(to, false, id)).await
    }

    /// The live letters in the account, as pulled.
    async fn mail(&self, hub: &TestHub) -> Vec<Value> {
        let (status, page) = hub
            .api(Method::GET, "sync?since=0", Some(&self.token), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        (page["records"].as_array().unwrap().iter())
            .filter(|r| r["kind"] == "mail" && !r["data"].is_null())
            .cloned()
            .collect()
    }

    /// The letters here stamped as `from`'s, opened.
    async fn letters_from(&self, hub: &TestHub, from: &MailParty) -> Vec<Letter> {
        let (sender, own) = (from.network_id(), self.party.network_id());
        (self.mail(hub).await.iter())
            .map(|record| {
                let stamp = &record["stamp"];
                assert_eq!(stamp["hub"], from.hub, "{stamp}");
                assert_eq!(stamp["sender"], from.id.to_string());
                let public = URL_SAFE_NO_PAD.encode(from.key);
                assert_eq!(stamp["public"], public);
                let data = URL_SAFE_NO_PAD
                    .decode(record["data"].as_str().unwrap())
                    .unwrap();
                let envelope = mail::Envelope {
                    sender: &sender,
                    recipient: &own,
                    between_hubs: true,
                };
                let id = stamp["letter"].as_str().unwrap();
                let key = mail_key(&[self.seed; 32]);
                mail::open(&key, &from.key, &envelope, id, &data).unwrap()
            })
            .collect()
    }
}

fn ok(answer: (StatusCode, Value)) -> Value {
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    answer.1
}

/// Two people of two hubs write to each other: only once the recipient lets them, by the
/// key their hub gives, and until a block; the id alone lets nobody of another hub in.
#[tokio::test]
async fn people_of_two_hubs_write_to_each_other() {
    let (one, two) = two_hubs().await;
    let alice = MailUser::with_key(&one, &Asker::on(&one).await, 1).await;
    let boris = MailUser::with_key(&two, &Asker::of(&two, "cousins").await, 2).await;

    let address = format!("olga.cousins@{}", two.name);
    let found = ok(lookup(&one, &alice.token, &address).await);
    assert_eq!(found["kind"], "person");
    assert_eq!(found["hub"], two.name);
    assert_eq!(found["account"], boris.party.id.to_string());
    assert_eq!(found["address"], "olga.cousins");
    let public = URL_SAFE_NO_PAD.encode(boris.party.key);
    assert_eq!(found["mail"]["public"], public);
    let by_id = ok(alice.post(&one, "lookup", MailUser::about(&boris)).await);
    assert_eq!(by_id, found);
    let nobody = format!("ivan.cousins@{}", two.name);
    refused(
        lookup(&one, &alice.token, &nobody).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );

    // My library only, then contacts without her.
    let denied = |answer| refused(answer, StatusCode::FORBIDDEN, "not_allowed");
    denied(alice.write(&one, &boris.party, "l1").await);
    boris.contacts(&two).await;
    denied(alice.write(&one, &boris.party, "l1").await);
    // Allowed by address: her hub says who she is.
    boris.rule(&two, "mail/allow", &alice).await;
    let settings = boris.settings(&two).await;
    assert_eq!(settings["allowed"][0]["hub"], one.name);
    assert_eq!(settings["allowed"][0]["address"], "olga.brothers");
    let first = ok(alice.write(&one, &boris.party, "l1").await);
    let again = ok(alice.write(&one, &boris.party, "l1").await);
    assert_eq!(first, again);
    let got = boris.letters_from(&two, &alice.party).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "letter l1");
    assert_eq!(
        boris.mail(&two).await[0]["stamp"]["address"],
        "olga.brothers"
    );

    // His answer comes: she wrote to him.
    alice.contacts(&one).await;
    ok(boris.write(&two, &alice.party, "r1").await);
    assert_eq!(alice.letters_from(&one, &boris.party).await.len(), 1);
    ok(alice.write(&one, &boris.party, "l2").await);

    // Not a person of his own hub who has her id.
    let eve = Asker::of(&two, "far").await;
    let same_id = "UPDATE accounts SET public_id = ?1 WHERE public_id = ?2";
    let eve_id: AccountId = eve.account.parse().unwrap();
    let ids = [alice.party.id.as_bytes(), eve_id.as_bytes()];
    assert_eq!(database(&two).execute(same_id, ids).unwrap(), 1);
    let eve = Asker {
        account: alice.party.id.to_string(),
        ..eve
    };
    let eve = MailUser::with_key(&two, &eve, 5).await;
    let mut body = eve.letter(&boris.party, false, "e1");
    body.as_object_mut().unwrap().remove("hub");
    denied(eve.post(&two, "mail", body).await);

    // A changed key is told; a look by the id gives it.
    let boris_new = MailUser { seed: 7, ..boris };
    boris_new.put_key(&two, 2).await;
    refused(
        alice.write(&one, &boris_new.party, "l3").await,
        StatusCode::CONFLICT,
        "stale_keys",
    );
    let by_id = ok(alice
        .post(&one, "lookup", MailUser::about(&boris_new))
        .await);
    assert_eq!(by_id["mail"]["generation"], 2);

    boris_new.rule(&two, "mail/block", &alice).await;
    denied(alice.write(&one, &boris_new.party, "l3").await);
    let settings = boris_new.settings(&two).await;
    assert_eq!(settings["allowed"], json!([]));
    assert_eq!(settings["blocked"][0]["hub"], one.name);
    boris_new.rule(&two, "mail/unblock", &alice).await;
    assert_eq!(boris_new.settings(&two).await["blocked"], json!([]));
    denied(alice.write(&one, &boris_new.party, "l3").await);
}

/// A letter that a hub sends without its answer coming back is sent again; one to a hub
/// that is down is unknown, not refused.
#[tokio::test]
async fn a_letter_to_a_silent_hub_may_be_sent_again() {
    let (one, two) = two_hubs().await;
    let alice = MailUser::with_key(&one, &Asker::on(&one).await, 1).await;
    let boris = MailUser::with_key(&two, &Asker::of(&two, "cousins").await, 2).await;
    boris.contacts(&two).await;
    boris.rule(&two, "mail/allow", &alice).await;
    ok(alice.write(&one, &boris.party, "l1").await);
    // As if the answer had been lost: the correspondent comes with the resend.
    let db = database(&one);
    db.execute("DELETE FROM mail_allow_elsewhere", []).unwrap();
    ok(alice.write(&one, &boris.party, "l1").await);
    let allowed = |db: &rusqlite::Connection| -> i64 {
        (db.query_row("SELECT count(*) FROM mail_allow_elsewhere", [], |r| {
            r.get(0)
        }))
        .unwrap()
    };
    assert_eq!(allowed(&db), 1);
    assert_eq!(boris.mail(&two).await.len(), 1);
    two.stop().await;
    let (status, answer) = alice.write(&one, &boris.party, "l2").await;
    assert_eq!(status, StatusCode::FAILED_DEPENDENCY);
    assert_eq!(answer["error"], "peer_unreachable");
}

impl Fake {
    /// A letter `id` of the made-up `sender` to `to`, a person or a `library`.
    fn letter(&self, hub: &TestHub, to: &MailParty, id: &str, edit: Value) -> Envelope {
        let writer = MailUser {
            token: String::new(),
            party: MailParty {
                hub: self.name.clone(),
                id: "cd".repeat(16).parse().unwrap(),
                key: [0; 32],
            },
            seed: 6,
        };
        let sealed = writer.letter(to, false, id)["data"].clone();
        let mut body = json!({
            "to": to.id.to_string(), "to_library": false, "id": id, "generation": 1,
            "data": sealed, "from_library": false,
            "sender": {
                "account": "cd".repeat(16), "library": "ab".repeat(16), "address": "eve.far",
            },
            "mail": {
                "generation": 1,
                "public": URL_SAFE_NO_PAD.encode(mail_key(&[6; 32]).public()),
            },
        });
        for (key, value) in edit.as_object().unwrap() {
            body[key] = value.clone();
        }
        self.call(hub, "letter", body)
    }
}

/// A used-up day refuses a new letter, not the word about one sent before; a refused first
/// letter to a library lets none of its letters in; the time is this hub's at the latest.
#[tokio::test]
async fn a_used_up_day_still_answers_a_letter_sent_again() {
    let (one, two) = two_hubs_with(|c| {
        c.mail.letters_per_day = 2;
        c.mail.new_correspondents_per_day = 1;
    })
    .await;
    let alice = MailUser::with_key(&one, &Asker::on(&one).await, 1).await;
    let boris = MailUser::with_key(&two, &Asker::of(&two, "cousins").await, 2).await;
    let clara = MailUser::with_key(&two, &Asker::of(&two, "far").await, 3).await;
    for person in [&boris, &clara] {
        person.contacts(&two).await;
        person.rule(&two, "mail/allow", &alice).await;
    }
    let spent = |answer| refused(answer, StatusCode::TOO_MANY_REQUESTS, "mail_limit");
    let first = ok(alice.write(&one, &boris.party, "l1").await);
    // No new correspondent today; the first one, whose answer got lost, is told.
    spent(alice.write(&one, &clara.party, "c1").await);
    let db = database(&one);
    db.execute("DELETE FROM mail_allow_elsewhere", []).unwrap();
    assert_eq!(ok(alice.write(&one, &boris.party, "l1").await), first);
    ok(alice.write(&one, &boris.party, "l2").await);
    spent(alice.write(&one, &boris.party, "l3").await);
    assert_eq!(ok(alice.write(&one, &boris.party, "l1").await), first);
    assert_eq!(boris.mail(&two).await.len(), 2);
    assert!(clara.mail(&two).await.is_empty());

    let nobody = MailParty {
        id: "12".repeat(16).parse().unwrap(),
        ..boris.party.clone()
    };
    let near = MailUser::with_key(&one, &Asker::of(&one, "near").await, 4).await;
    let letter = near.letter(&nobody, true, "n1");
    refused(
        near.post(&one, "mail", letter).await,
        StatusCode::NOT_FOUND,
        "no_such_address",
    );
    let awaited: i64 =
        (db.query_row("SELECT count(*) FROM mail_awaited", [], |r| r.get(0))).unwrap();
    assert_eq!(awaited, 0);
}

/// A letter that a slow hub took is delivered when that hub took it, not when the call to
/// it began: a resend would tell another time.
#[tokio::test]
async fn a_letter_to_a_slow_hub_has_the_time_it_was_taken() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |_| {}).await;
    let lender = Lender::on(&hub).await;
    let account = "cd".repeat(16);
    let request = fake.request(&hub, &lender.id, &account, "r1");
    ok(send(&hub, &request, 1).await);
    let alice = MailUser::with_key(&hub, &Asker::on(&hub).await, 1).await;
    // The latest time it can claim: the hub cuts it to its own now.
    fake.edit(|s| {
        s.answer = (
            StatusCode::OK,
            json!({ "delivered_at": i64::MAX, "new": true }),
        );
        s.delay = Duration::from_millis(1100);
    });

    let to = MailParty {
        hub: fake.name.clone(),
        id: "12".repeat(16).parse().unwrap(),
        key: mail_key(&[2; 32]).public(),
    };
    let started = now();
    let sent = ok(alice
        .post(&hub, "mail", alice.letter(&to, true, "l1"))
        .await);
    let at = sent["delivered_at"].as_i64().unwrap();
    assert!((started + 1..=now()).contains(&at), "{started} {at}");

    let started = now();
    let letter = json!({
        "to": account, "hub": fake.name, "id": "a1", "generation": 1, "from_generation": 1,
        "data": sealed_record(),
    });
    let sent = ok(lender.post(&hub, "library/mail/auto", letter).await);
    let at = sent["delivered_at"].as_i64().unwrap();
    assert!((started + 1..=now()).contains(&at), "{started} {at}");
}

/// A library's calls about letters to another hub are counted, whatever comes of them; the
/// time another hub claims is not believed past now.
#[tokio::test]
async fn a_librarys_letters_to_another_hub_have_a_day() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |c| c.mail.library_letters_per_day = 3).await;
    let lender = Lender::on(&hub).await;
    // Someone of the other hub asks for access: the library may write to them.
    let account = "cd".repeat(16);
    let request = fake.request(&hub, &lender.id, &account, "r1");
    ok(send(&hub, &request, 1).await);
    let letter = |id: &str| {
        json!({
            "to": account, "hub": fake.name, "id": id, "generation": 1, "from_generation": 1,
            "data": sealed_record(),
        })
    };
    let far = json!({ "delivered_at": i64::MAX, "new": true });
    fake.edit(|s| s.answer = (StatusCode::OK, far));
    let sent = ok(lender.post(&hub, "library/mail/auto", letter("a1")).await);
    assert!(sent["delivered_at"].as_i64().unwrap() <= now());
    fake.edit(|s| s.answer = (StatusCode::FORBIDDEN, json!({ "error": "no_mail_key" })));
    let calls = fake.calls();
    let (_, answer) = lender.post(&hub, "library/mail/auto", letter("a2")).await;
    assert_eq!(answer["error"], "no_mail_key");
    let key = format!("library/mail/key/{account}?hub={}", fake.name);
    let (_, answer) = lender.get(&hub, &key).await;
    assert_eq!(answer["error"], "no_mail_key");
    refused(
        lender.get(&hub, &key).await,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
    );
    refused(
        lender.post(&hub, "library/mail/auto", letter("a3")).await,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
    );
    assert_eq!(fake.calls(), calls + 2);
}

/// What a hostile hub says about its letters lets none in that the recipient did not: a
/// library must have been written to, a person allowed, each under that hub's name.
#[tokio::test]
async fn a_hostile_hub_gets_no_letter_in() {
    let fake = Fake::start().await;
    let hub = hub_with(&[&fake.name], |c| c.mail.letters_per_day = 2).await;
    let olga = MailUser::with_key(&hub, &Asker::on(&hub).await, 1).await;
    olga.contacts(&hub).await;
    let ivan = MailUser::with_key(&hub, &Asker::of(&hub, "cousins").await, 2).await;
    // Ivan is allowed; a person of the other hub with his id is not he.
    let body = json!({ "account": ivan.party.id.to_string() });
    let (status, _) = olga.post(&hub, "mail/allow", body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let letter = |id: &str, edit: Value| fake.letter(&hub, &olga.party, id, edit);
    let as_ivan = json!({ "sender": {
        "account": ivan.party.id.to_string(), "library": "ab".repeat(16), "address": "eve.far",
    }});
    for edit in [json!({}), as_ivan] {
        refused(
            send(&hub, &letter("x1", edit), 1).await,
            StatusCode::FORBIDDEN,
            "not_allowed",
        );
    }
    let far = "ef".repeat(16);
    let library = json!({
        "from_library": true,
        "sender": { "account": far, "library": far, "address": "far" },
    });
    let (status, answer) = send(&hub, &letter("x2", library.clone()), 1).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(answer["error"], "no_reply_allowance");
    // Nor in forms that no hub sends.
    let address = |address: &str| {
        json!({ "sender": {
            "account": "cd".repeat(16), "library": "ab".repeat(16), "address": address,
        }})
    };
    for edit in [
        address("eve.far@else.example"),
        address("far"),
        json!({ "from_library": true }),
        json!({ "from_library": true, "to_library": true }),
        json!({ "mail": { "generation": 1, "public": "AAAA" } }),
        json!({ "id": "a/b" }),
    ] {
        let (status, answer) = send(&hub, &letter("x3", edit.clone()), 1).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{edit}: {answer}");
    }
    assert!(olga.mail(&hub).await.is_empty());

    // Allowed, the made-up person has a day of her own, and a letter sent again is not
    // another one.
    let person = json!({
        "account": "cd".repeat(16), "library": "ab".repeat(16), "address": "eve.far",
        "mail": { "generation": 1, "public": URL_SAFE_NO_PAD.encode([9; 32]) },
    });
    fake.edit(|s| s.answer = (StatusCode::OK, person));
    let eve = json!({ "account": "cd".repeat(16), "hub": fake.name });
    let (status, answer) = olga.post(&hub, "mail/allow", eve).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{answer}");
    for id in ["y1", "y1", "y2", "y2"] {
        ok(send(&hub, &letter(id, json!({})), 1).await);
    }
    refused(
        send(&hub, &letter("y3", json!({})), 1).await,
        StatusCode::TOO_MANY_REQUESTS,
        "mail_limit",
    );
    ok(send(&hub, &letter("y1", json!({})), 1).await);
    assert_eq!(olga.mail(&hub).await.len(), 2);

    // An answer about somebody else, or none of a person, lets nobody in.
    let other = json!({ "account": "12".repeat(16), "hub": fake.name });
    refused(
        olga.post(&hub, "mail/allow", other).await,
        StatusCode::FAILED_DEPENDENCY,
        "peer_unreachable",
    );
}

/// Letters to a library of another hub and its replies; a silent hub holds up the replies
/// to its people only, and no removal.
#[tokio::test]
async fn a_library_answers_letters_of_another_hub() {
    let (one, two) = two_hubs().await;
    let lib = Lib::registered(&two).await;
    takes_requests(&lib, false).await;
    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    let alice = MailUser::with_key(&one, &olga.asker, 1).await;
    let library = MailParty::library(&two, &olga);
    let letter = |id: &str| alice.letter(&library, true, id);
    let first = ok(alice.post(&one, "mail", letter("q1")).await);
    round(&lib).await;
    // Sent again after the library took it: delivered, and not there twice.
    assert!(first["delivered_at"].is_i64());
    ok(alice.post(&one, "mail", letter("q1")).await);
    round(&lib).await;
    let count: i64 = lib.value("SELECT count(*) FROM hub_letters");
    assert_eq!(count, 1);
    let person = AccountId::new(alice.party.network_id()).to_string();
    let page = lib
        .get(&format!("/dashboard/letters?show=all&with={person}"))
        .await
        .body;
    assert!(page.contains("letter q1"), "{page}");
    assert!(page.contains(&format!("olga.brothers@{}", one.name)));

    // Her key changes before the reply goes: the library asks her hub for it.
    let reply = async |account: &str, text: &str| {
        let form = [("action", "reply"), ("account", account), ("text", text)];
        let answer = lib.post("/dashboard/letters", &form).await;
        assert!(
            answer.location().ends_with("done=replied"),
            "{}",
            answer.body
        );
    };
    reply(&person, "Yes.").await;
    let mut alice = alice;
    alice.seed = 8;
    alice.party.key = mail_key(&[8; 32]).public();
    alice.put_key(&one, 2).await;
    round(&lib).await;
    let got = alice.letters_from(&one, &library).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].text, "Yes.");
    assert!(got[0].by_person);
    assert_eq!(got[0].reply_to.as_deref(), Some("q1"));

    // A person of the library's own hub writes too, and olga gets access.
    olga.ask(&one).await;
    round(&lib).await;
    on_page(&lib, &[("action", "allow"), ("request", "o1")], "decided").await;
    round(&lib).await;
    assert_eq!(access::grants(&lib.userdata.lock()).unwrap().len(), 1);
    let near = MailUser::with_key(&two, &Asker::of(&two, "cousins").await, 3).await;
    let library_id = lib.hub_library().library_id;
    let (near_id, letter) = (near.party.id, "n1");
    let sealed = {
        let envelope = mail::Envelope {
            sender: near_id.as_bytes(),
            recipient: library_id.as_bytes(),
            between_hubs: false,
        };
        let letter: Letter = serde_json::from_value(json!({
            "id": letter, "at": 1, "from": { "name": "Near" }, "text": "Hello",
        }))
        .unwrap();
        let key = mail_key(&[3; 32]);
        mail::seal(&key, &library.key, 1, &envelope, &letter, [4; 32]).unwrap()
    };
    let body = json!({
        "to": library_id.to_string(), "library": true, "id": letter, "generation": 1,
        "from_generation": 1, "data": URL_SAFE_NO_PAD.encode(sealed),
    });
    ok(near.post(&two, "mail", body).await);
    round(&lib).await;

    one.stop().await;
    reply(&person, "Another word.").await;
    reply(&near_id.to_string(), "Hello, neighbour.").await;
    round(&lib).await;
    assert_eq!(near.mail(&two).await.len(), 1);
    let waiting = "SELECT count(*) FROM hub_letters
                   WHERE direction = 'out' AND sent_at IS NULL AND error IS NULL";
    assert_eq!(lib.value::<i64>(waiting), 1);
    let waits: String = lib.value("SELECT who FROM hub_waits");
    assert_eq!(waits, one.name);
    // Her access ends without the word, and without the letter.
    writes_of_removals(&lib);
    lib.sql("DELETE FROM hub_waits");
    let remove = [("action", "remove"), ("account", person.as_str())];
    on_page(&lib, &remove, "removed").await;
    round(&lib).await;
    assert!(access::grants(&lib.userdata.lock()).unwrap().is_empty());
    // And no letter waits for a hub that may not hear it any more.
    let ended = "SELECT count(*) FROM hub_letters WHERE error = 'access_ended'";
    assert_eq!(lib.value::<i64>(ended), 1);
}

/// Sends `method` to the read `path` of `hub` as a browser on a page of `origin` does.
async fn browser_read(
    hub: &TestHub,
    method: Method,
    path: &str,
    origin: Option<&str>,
    token: Option<&str>,
) -> Response {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, &hub.name);
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = request.body(axum::body::Body::empty()).unwrap();
    tower::ServiceExt::oneshot(hub.app.clone(), request)
        .await
        .unwrap()
}

fn allowed_origin(response: &Response) -> Option<&str> {
    let value = response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)?;
    Some(value.to_str().unwrap())
}

/// V3 Phase 59: the reader of another hub reads the catalog here in a browser, as long as
/// the operator exchanges with that hub; no other page does, and nothing but the reads.
#[tokio::test]
async fn the_reader_of_another_hub_reads_directly() {
    let (one, two) = two_hubs().await;
    let lib = showcase_library(&two).await;
    round(&lib).await;
    let scope = [("path", "sf"), ("open", "1"), ("scope", "audience")];
    lib.post("/showcase", &scope).await;
    takes_requests(&lib, false).await;
    let theirs = format!("http://{}", one.name);
    let index = "/api/audience/index";

    // Without a token nobody learns which hubs this one knows: a preflight and a refusal
    // are the same for every hub, met or not.
    for origin in [theirs.as_str(), "https://unknown.example"] {
        for method in [Method::OPTIONS, Method::GET] {
            let first = browser_read(&two, method, index, Some(origin), None).await;
            assert_eq!(allowed_origin(&first), Some(origin));
        }
    }

    let olga = Reader::new(&one, Asker::on(&one).await, &lib, &two, "o1").await;
    let reads = async || {
        let (_, account) = one
            .api(Method::GET, "account", Some(&olga.asker.token), None)
            .await;
        account["reads_from"].clone()
    };
    assert_eq!(reads().await, json!([]), "nothing was asked for yet");
    olga.ask(&one).await;
    assert_eq!(reads().await, json!([format!("http://{}", two.name)]));
    round(&lib).await;
    on_page(&lib, &[("action", "allow"), ("request", "o1")], "decided").await;
    round(&lib).await;
    let grant = olga.grant(&one).await.expect("a grant");
    round(&lib).await;
    let token = Some(grant.read_token.as_str());

    let preflight = browser_read(&two, Method::OPTIONS, index, Some(&theirs), None).await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(allowed_origin(&preflight), Some(theirs.as_str()));
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "authorization, if-none-match"
    );
    let read = browser_read(&two, Method::GET, index, Some(&theirs), token).await;
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(allowed_origin(&read), Some(theirs.as_str()));
    assert_eq!(read.headers()[header::VARY], "Origin");
    let exposed = &read.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS];
    assert_eq!(exposed, "etag, retry-after");
    // A refusal is told too: the reader learns that the access ended.
    let ended = browser_read(&two, Method::GET, index, Some(&theirs), Some("gone")).await;
    assert_eq!(ended.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(allowed_origin(&ended), Some(theirs.as_str()));
    let lent = format!("/api/lent/{}/manifest", "0".repeat(32));
    let missing = browser_read(&two, Method::GET, &lent, Some(&theirs), token).await;
    assert_eq!(allowed_origin(&missing), Some(theirs.as_str()));

    // Another page, another spelling of the hub, and the rest of the API.
    let https = format!("https://{}", one.name);
    for origin in ["https://evil.example", "null", &https, &one.name] {
        let read = browser_read(&two, Method::GET, index, Some(origin), token).await;
        assert_eq!(read.status(), StatusCode::OK);
        assert_eq!(allowed_origin(&read), None, "{origin}");
    }
    for path in ["/api/account", "/api/info", "/api/sync"] {
        let answer = browser_read(&two, Method::GET, path, Some(&theirs), None).await;
        assert_eq!(allowed_origin(&answer), None, "{path}");
    }

    // The operators' word holds on both sides.
    let deny = |hub: &TestHub, name: &str| {
        let hub = hub.state.hub();
        assert!(hub.set_peer_rule(name, Rule::Deny, "why", now()).unwrap());
    };
    deny(&two, &one.name);
    let denied = browser_read(&two, Method::GET, index, Some(&theirs), token).await;
    assert_eq!(allowed_origin(&denied), None);
    deny(&one, &two.name);
    assert_eq!(reads().await, json!([]));
}
