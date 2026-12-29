//! Exchange between hubs (V3 Phase 58, `shelfgauge::hub::network`): real hubs on
//! loopback ports, each named `127.0.0.1:<port>` and listed in the others'
//! `[network] private_peers`, and a made-up hub ([`Fake`]) for what a hostile one does.

mod common;

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use shelfgauge::hub::config::{Exchange, HubConfig};
use shelfgauge::hub::network::{Envelope, FORWARD_PATH, FORWARD_VERSION, Rule, SIGNATURE_HEADER};
use shelfgauge_core::card::{Found, Verdict, judge};
use shelfgauge_core::crypto::{SignLabel, SigningKey, sign};

use common::hub::{Lib, TestHub};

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
    let (a, b) = (TestHub::listener(), TestHub::listener());
    let (one, two) = (name_of(&a), name_of(&b));
    (
        TestHub::start_on(a, |c| networked(c, &one, &[&two])).await,
        TestHub::start_on(b, |c| networked(c, &two, &[&one])).await,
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
                    let mut s = forward.lock().unwrap();
                    s.calls.push(body);
                    let (status, answer) = s.answer.clone();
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
    // A person of another hub is not reached yet.
    let person = format!("admin.{address}");
    refused(
        lookup(&one, &phone.token, &person).await,
        StatusCode::BAD_REQUEST,
        "other_hub",
    );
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
        op: "letter".into(),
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
