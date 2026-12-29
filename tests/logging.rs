//! Logging end to end: request spans and end events, the never-logged rule (queries,
//! bodies, credentials), spans carried to blocking and parser threads, the JSON format
//! and untrusted names that try to forge log lines.

mod common;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::Capture;
use http_body_util::BodyExt;
use shelfgauge::config::Config;
use shelfgauge::container::ReadLimits;
use shelfgauge::format::Registry;
use shelfgauge::library::Library;
use shelfgauge::logging::LogFormat;
use shelfgauge::scanner::{BackgroundScan, ScanProgress, Scanner};
use shelfgauge::storage::books::all_books;
use shelfgauge::storage::{open_read_pool, open_writer};
use shelfgauge::web::{self, AppState};
use tower::ServiceExt;

/// An FB2 book with unbalanced tags: parsing it logs "repaired unbalanced tags".
const UNBALANCED: &[u8] = include_bytes!("fixtures/fb2/unbalanced.fb2");

const HOST: &str = "localhost:8742";
const ORIGIN: &str = "http://localhost:8742";

/// A scanned library with one book, and its app.
struct TestServer {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    scan: Arc<BackgroundScan>,
    book: i64,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.scan.shutdown();
    }
}

/// A library with the book `data` at `path` (or in `zip` under the entry `path`).
fn server(path: &str, zip: Option<&str>, data: &[u8]) -> TestServer {
    server_with(path, zip, data, Config::default())
}

/// [`server`] with `config`.
fn server_with(path: &str, zip: Option<&str>, data: &[u8], config: Config) -> TestServer {
    // Before anything logs: see `common::Quiet`.
    drop(Capture::default().dispatch("off", LogFormat::Text, false));
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    match zip {
        Some(zip) => {
            let file = std::fs::File::create(dir.path().join(zip)).unwrap();
            let mut out = zip::ZipWriter::new(file);
            out.start_file(path, zip::write::SimpleFileOptions::default())
                .unwrap();
            out.write_all(data).unwrap();
            out.finish().unwrap();
        }
        None => std::fs::write(dir.path().join(path), data).unwrap(),
    }
    let mut conn = open_writer(&library.db_path()).unwrap();
    let registry = Registry::with_builtin_formats();
    Scanner {
        library: &library,
        exclude: &[],
        registry: &registry,
        reread: false,
        limits: ReadLimits::default(),
        threads: 1,
        progress: &ScanProgress::default(),
        cancel: &AtomicBool::new(false),
    }
    .run(&mut conn)
    .unwrap();
    let books = all_books(&conn).unwrap();
    assert_eq!(books.len(), 1);
    let pool = open_read_pool(&library.db_path(), 2).unwrap();
    let scan = Arc::new(BackgroundScan::new(library.clone(), Vec::new()));
    // No request of these tests is logged as slow, even on a slow machine.
    let state = AppState::new(library, &config, pool, Arc::clone(&scan))
        .with_slow_request(std::time::Duration::from_secs(60));
    TestServer {
        _dir: dir,
        router: common::local(web::router(state.clone())),
        state,
        scan,
        book: books[0].id,
    }
}

impl TestServer {
    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn get(&self, uri: &str) -> (StatusCode, String) {
        self.send(request(Method::GET, uri, &[], Body::empty()))
            .await
    }

    async fn post(&self, uri: &str, content_type: &str, body: String) -> (StatusCode, String) {
        let headers = [
            (header::ORIGIN.as_str(), ORIGIN),
            (header::CONTENT_TYPE.as_str(), content_type),
        ];
        self.send(request(Method::POST, uri, &headers, Body::from(body)))
            .await
    }
}

fn request(method: Method, uri: &str, headers: &[(&str, &str)], body: Body) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(body).unwrap()
}

#[tokio::test]
async fn requests_log_their_route_template_status_and_latency() {
    let server = server("book.fb2", None, UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Text,
        false,
    ));
    assert_eq!(
        server.get(&format!("/book/{}", server.book)).await.0,
        StatusCode::OK
    );
    assert_eq!(server.get("/no/such/page").await.0, StatusCode::NOT_FOUND);

    let log = capture.text();
    let card = log
        .lines()
        .find(|l| l.contains("route=/book/{id} profile=1}") && l.contains(" status=200 "))
        .unwrap_or_else(|| panic!("no end event of the book card in\n{log}"));
    assert!(card.contains(" DEBUG request{id="), "{card}");
    // The profile id is recorded on the span (never the name).
    assert!(
        card.contains(" method=GET route=/book/{id} profile=1}"),
        "{card}"
    );
    assert!(card.contains(" latency_ms="), "{card}");
    assert!(
        log.lines()
            .any(|l| l.contains("route=-}") && l.contains(" status=404 ")),
        "{log}"
    );
    assert!(!log.contains("/no/such/page"), "{log}");
    assert!(
        !log.contains('\x1b'),
        "no colours when not on a terminal:\n{log}"
    );
}

/// Requests with secrets in the query, the body and the credential headers, at the
/// most verbose levels and in both formats, log none of them.
#[tokio::test]
async fn queries_bodies_and_credentials_are_never_logged() {
    for format in [LogFormat::Text, LogFormat::Json] {
        for filter in ["info,shelfgauge=trace", "trace"] {
            let server = server("book.fb2", None, UNBALANCED);
            let capture = Capture::default();
            let _log = tracing::dispatcher::set_default(&capture.dispatch(filter, format, true));
            let book = server.book;

            let (status, _) = server.get(&format!("/book/{book}/find?q=SECRETfind")).await;
            assert_eq!(status, StatusCode::OK);
            server
                .get(&format!("/book/{book}/read?find=SECRETread&hit=1"))
                .await;
            server.get("/search?q=SECRETsearch").await;
            let (status, created) = server
                .post(
                    &format!("/book/{book}/annotations"),
                    "application/json",
                    r#"{"block":"b2","note":"SECRETnote"}"#.to_owned(),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            let created: serde_json::Value = serde_json::from_str(&created).unwrap();
            let annotation = created["id"].as_str().unwrap();
            server
                .post(
                    &format!("/annotation/{annotation}/note"),
                    "application/x-www-form-urlencoded",
                    "note=SECRETedit".to_owned(),
                )
                .await;
            server
                .post(
                    "/settings",
                    "application/x-www-form-urlencoded",
                    "library.page_size=SECRETform".to_owned(),
                )
                .await;
            server
                .send(request(
                    Method::GET,
                    "/",
                    &[
                        (header::AUTHORIZATION.as_str(), "Bearer SECRETauth"),
                        (header::COOKIE.as_str(), "sg=SECRETcookie"),
                    ],
                    Body::empty(),
                ))
                .await;

            let log = capture.text();
            assert!(
                log.contains("/book/{id}/find") && log.contains("/annotation/{id}/note"),
                "the requests are logged ({format:?}, {filter}):\n{log}"
            );
            assert!(
                !log.contains("SECRET"),
                "a secret is logged ({format:?}, {filter}):\n{log}"
            );
        }
    }
}

/// Lines logged on the blocking thread of `AppState::db`/`user_db` and on the parser
/// thread carry the request span.
#[tokio::test]
async fn blocking_and_parser_threads_keep_the_request_span() {
    let server = server("book.fb2", None, UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Text,
        true,
    ));
    // `user_db`, then the parser thread: the book is parsed for the first time.
    let (status, _) = server
        .post(
            &format!("/book/{}/annotations", server.book),
            "application/json",
            r#"{"block":"b2"}"#.to_owned(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    // `db`: the statistics, timed by their span.
    assert_eq!(server.get("/stats").await.0, StatusCode::OK);

    let log = capture.text();
    let repaired = log
        .lines()
        .find(|l| l.contains("repaired unbalanced tags"))
        .unwrap_or_else(|| panic!("no parser line in\n{log}"));
    assert!(
        repaired.contains("request{id=")
            && repaired.contains("route=/book/{id}/annotations profile=1}"),
        "{repaired}"
    );
    assert!(repaired.contains("book{path=\"book.fb2\"}"), "{repaired}");
    let stats = log
        .lines()
        .find(|l| l.contains("library_stats: ") && l.contains("close"))
        .unwrap_or_else(|| panic!("no timing of the statistics in\n{log}"));
    assert!(stats.contains("route=/stats profile=1}"), "{stats}");
    assert!(stats.contains("time.busy="), "{stats}");
}

/// The default `-v` filter (`shelfgauge=debug`) also covers the core crate, whose
/// spans have targets `shelfgauge_core::…`: the timing of a search is logged.
#[tokio::test]
async fn the_filter_covers_the_core_crate() {
    let server = server("book.fb2", None, UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "warn,shelfgauge=debug",
        LogFormat::Text,
        true,
    ));
    let (status, _) = server
        .get(&format!("/book/{}/find?q=the", server.book))
        .await;
    assert_eq!(status, StatusCode::OK);

    let log = capture.text();
    let find = log
        .lines()
        .find(|l| l.contains("find: ") && l.contains("close"))
        .unwrap_or_else(|| panic!("no timing of the search in\n{log}"));
    assert!(find.contains("shelfgauge_core::"), "{find}");
    assert!(find.contains("route=/book/{id}/find profile=1}"), "{find}");
}

#[tokio::test]
async fn json_logs_are_one_object_per_line_with_the_span_chain() {
    let server = server("book.fb2", None, UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Json,
        true,
    ));
    server.get(&format!("/book/{}/read", server.book)).await;
    server.get("/missing").await;

    let log = capture.text();
    assert!(log.lines().count() >= 3, "{log}");
    let mut routes = Vec::new();
    for line in log.lines() {
        let value: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
        assert!(value.is_object(), "{line}");
        assert!(
            value["level"].is_string() && value["fields"].is_object(),
            "{line}"
        );
        if let Some(status) = value["fields"]["status"].as_u64() {
            let spans = value["spans"].as_array().unwrap();
            assert_eq!(spans[0]["name"], "request", "{line}");
            routes.push((spans[0]["route"].as_str().unwrap().to_owned(), status));
        }
    }
    assert_eq!(
        routes,
        [("/book/{id}/read".to_owned(), 200), ("-".to_owned(), 404)]
    );
    assert!(
        log.contains("\"message\":\"repaired unbalanced tags\""),
        "{log}"
    );
}

/// Archive entry names are untrusted: a newline in one must not start a second log
/// line in the `text` format. (Header values cannot hold a newline: `http` refuses it.)
#[tokio::test]
async fn untrusted_values_cannot_forge_log_lines() {
    let server = server("a\nINFO forged entry.fb2", Some("shelf.zip"), UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Text,
        false,
    ));
    let (status, _) = server.get(&format!("/book/{}/read", server.book)).await;
    assert_eq!(status, StatusCode::OK);
    let log = capture.text();
    assert!(
        log.contains(r#"path="shelf.zip/a\nINFO forged entry.fb2""#),
        "the entry name is escaped:\n{log}"
    );
    for line in log.lines() {
        assert!(
            line.starts_with(|c: char| c.is_ascii_digit()),
            "a line that is not a log event: {line:?}\n{log}"
        );
    }
}

/// Profiles: events carry the profile id only; names, PINs and session tokens never
/// reach the log, not even at trace level.
#[tokio::test]
async fn profile_names_pins_and_tokens_are_never_logged() {
    let server = server("book.fb2", None, UNBALANCED);
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", LogFormat::Text, false));
    let form = "application/x-www-form-urlencoded";
    let send = |uri: &str, body: &str, cookie: Option<&str>| {
        let mut headers = vec![
            (header::ORIGIN.as_str(), ORIGIN.to_owned()),
            (header::CONTENT_TYPE.as_str(), form.to_owned()),
        ];
        if let Some(cookie) = cookie {
            headers.push((
                header::COOKIE.as_str(),
                format!("shelfgauge-profile={cookie}"),
            ));
        }
        let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let request = request(Method::POST, uri, &headers, Body::from(body.to_owned()));
        let router = server.router.clone();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let token = response
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("shelfgauge-profile="))
                .map(|v| v.split(';').next().unwrap().to_owned());
            (response.status(), token)
        }
    };
    let (status, owner) = send(
        "/settings/profiles",
        "name=Zebulon+Secretname&pin=86420",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let owner = owner.unwrap();
    let (status, _) = send("/profiles/2/pin", "pin=11111&next=/", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, token) = send("/profiles/2/pin", "pin=86420&next=/", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let token = token.unwrap();
    let (status, renewed) = send(
        "/profile",
        "action=set-pin&current_pin=86420&new_pin=97531&confirm_pin=97531",
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let renewed = renewed.unwrap();

    let log = capture.text();
    assert!(
        log.contains("profile added") && log.contains("profile=2"),
        "{log}"
    );
    assert!(
        log.contains("pin rejected") && log.contains("profile selected"),
        "{log}"
    );
    assert!(log.contains("route=/profile profile=2}"), "{log}");
    for secret in [
        "Secretname",
        "Zebulon",
        "86420",
        "11111",
        "97531",
        &owner,
        &token,
        &renewed,
    ] {
        assert!(!log.contains(secret), "{secret} in\n{log}");
    }
}

/// Passwords, login form bodies and the tokens of password sessions never reach the
/// log; requests from other devices are marked `remote=true`.
#[tokio::test]
async fn passwords_and_login_forms_are_never_logged() {
    let mut config = Config::default();
    config.server.auth = shelfgauge::config::AuthMode::Password;
    config.server.bind = "100.64.0.1".parse().unwrap();
    let server = server_with("book.fb2", None, UNBALANCED, config);
    let hash = shelfgauge::profiles::password::hash("Quokka-Passphrase-1").unwrap();
    shelfgauge::profiles::store::set_password_hash(
        &server.state.userdata().lock(),
        shelfgauge::profiles::ProfileId::FIRST,
        Some(&hash),
        0,
    )
    .unwrap();
    let phone = common::from_peer(web::router(server.state.clone()), "100.64.0.2:40000");
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", LogFormat::Text, false));
    let send = |uri: &str, body: &str, cookie: Option<&str>| {
        let mut builder = Request::post(uri)
            .header(header::HOST, "100.64.0.1:8742")
            .header(header::ORIGIN, "http://100.64.0.1:8742")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, format!("shelfgauge-profile={cookie}"));
        }
        let request = builder.body(Body::from(body.to_owned())).unwrap();
        let router = phone.clone();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let token = response
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("shelfgauge-profile="))
                .map(|v| v.split(';').next().unwrap().to_owned());
            (response.status(), token)
        }
    };
    let (status, _) = send("/login/1", "password=Wombat-Guess-22&next=/", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, token) = send("/login/1", "password=Quokka-Passphrase-1&remember=1", None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let token = token.unwrap();
    let (status, _) = send(
        "/profile",
        "action=set-password&current_password=Quokka-Passphrase-1\
         &new_password=Numbat-Newphrase-3&confirm_password=Numbat-Newphrase-3",
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let log = capture.text();
    assert!(
        log.contains("password rejected") && log.contains("logged in"),
        "{log}"
    );
    assert!(log.contains("password changed"), "{log}");
    assert!(log.contains("route=/login/{id} remote=true}"), "{log}");
    for secret in [
        "Quokka",
        "Wombat",
        "Numbat",
        "Passphrase",
        "password=",
        &token,
        &hash,
    ] {
        assert!(!log.contains(secret), "{secret} in\n{log}");
    }
}

/// Publications: building, sealing and opening (also failing to open) a publication
/// never logs its book key, its id or the book's text, not even at trace level.
#[test]
fn publication_keys_and_ids_are_never_logged() {
    use shelfgauge::config::{ImageMode, ReaderConfig};
    use shelfgauge::format::BookParser;
    use shelfgauge::format::fb2::Fb2Parser;
    use shelfgauge::publication::format::{BlobPath, PublicationId};
    use shelfgauge::publication::{BookInfo, BookKey, build, open};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", LogFormat::Text, false));
    let content = shelfgauge::format::run_with_parser_stack(|| {
        Fb2Parser.parse_content(include_bytes!("fixtures/fb2/full.fb2"))
    })
    .unwrap();
    let key = BookKey::new([0x6b; 32]);
    let id = PublicationId::new([0x1d; 16]);
    let info = BookInfo {
        title: "Secret Title".into(),
        content_key: vec![0x3c; 16],
        ..BookInfo::default()
    };
    let publication = build(
        &info,
        &content,
        None,
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let sealed = publication.seal(&id, &key, &[]).unwrap();
    for (path, blob) in &sealed {
        open(&id, &key, *path, blob, 1 << 26).unwrap();
        let error = open(&id, &BookKey::new([0; 32]), *path, blob, 1 << 26).unwrap_err();
        tracing::warn!(%error, "opening failed");
    }
    let error = open(&id, &key, BlobPath::Manifest, &sealed[1].1, 1 << 26).unwrap_err();
    tracing::warn!(%error, ?id, ?key, "opening failed");

    let log = capture.text();
    assert!(log.contains("opening failed"), "{log}");
    for secret in ["6b".repeat(32), "1d".repeat(16), "3c".repeat(16)] {
        assert!(!log.contains(&secret), "{log}");
    }
    assert!(!log.contains("Secret Title"), "{log}");
    assert!(!log.contains("[107, 107"), "key bytes in {log}");
}

/// The hub never logs tokens (library and device), pairing and invite secrets, hub
/// invite codes, login keys, salts, key bundles, invite payloads, addresses, names and
/// handles, public library and account ids, publication ids or bodies (blobs,
/// records, device names) or client addresses (behind a trusted proxy), also not when
/// requests fail or are rate limited; libraries and accounts appear as internal ids
/// and routes as templates.
#[tokio::test]
async fn hub_secrets_and_publication_ids_are_never_logged() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use shelfgauge::hub::config::HubConfig;
    use shelfgauge::hub::{Hub, HubState};

    drop(Capture::default().dispatch("off", LogFormat::Text, false));
    let dir = tempfile::tempdir().unwrap();
    let b64 = |data: &[u8]| URL_SAFE_NO_PAD.encode(data);
    for format in [LogFormat::Text, LogFormat::Json] {
        let data = tempfile::tempdir_in(dir.path()).unwrap();
        let mut config = HubConfig::default();
        config.server.trusted_proxies = vec!["127.0.0.1".into()];
        // Library, prelogin, two sign-ins, preview, redeem, pair and a reused pairing
        // secret; the next is limited.
        config.limits.public_requests_per_hour = 8;
        let hub = Hub::with_config(data.path(), config).unwrap();
        let (invite, _) = hub.invite(shelfgauge::annotations::now()).unwrap();
        let state = HubState::new(hub);
        let app = common::local(shelfgauge::hub::router(state.clone()));
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", format, false));
        let send = |method: Method, uri: String, token: Option<String>, body: Body| {
            let app = app.clone();
            async move {
                let mut request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "localhost:8743")
                    .header("x-forwarded-for", "198.51.100.77")
                    .header(header::CONTENT_TYPE, "application/json");
                if let Some(token) = token {
                    request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
                }
                let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
                let status = response.status();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&body).ok(),
                )
            }
        };
        let json = |value: serde_json::Value| Body::from(value.to_string());
        let (status, created) = send(
            Method::POST,
            "/api/libraries".into(),
            None,
            json(serde_json::json!({
                "invite": invite.as_str(),
                "handle": "wombat-hall",
                "owner_name": "quokka-admin",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created = created.unwrap();
        let library = created["token"].as_str().unwrap().to_owned();
        let library_id = created["library"].as_str().unwrap().to_owned();
        let owner_id = created["owner"].as_str().unwrap().to_owned();
        let payload = b64(b"Invite-Payload-Ciphertext");
        let (_, member_invite) = send(
            Method::POST,
            "/api/library/invites".into(),
            Some(library.clone()),
            json(serde_json::json!({ "payload": payload })),
        )
        .await;
        let member_invite = member_invite.unwrap();
        let invite_secret = member_invite["secret"].as_str().unwrap().to_owned();
        let invite_id = member_invite["id"].as_str().unwrap().to_owned();
        send(
            Method::POST,
            "/api/invites/preview".into(),
            None,
            json(serde_json::json!({ "secret": invite_secret })),
        )
        .await;
        let login_key = b64(&[0x4b; 32]);
        let salt = b64(b"Salt-Bytes-Tapir");
        let bundle = b64(b"Bundle-Ciphertext-Dingo");
        let password = serde_json::json!({
            "login_key": login_key,
            "salt": salt,
            "kdf": { "memory_kib": 19456, "iterations": 2 },
            "bundle": bundle,
        });
        let name = b64(b"Device-Name-Ciphertext");
        let (status, redeemed) = send(
            Method::POST,
            "/api/invites/redeem".into(),
            None,
            json(serde_json::json!({
                "secret": invite_secret,
                "name": "okapi-member",
                "password": password,
                "device_name": name,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let redeemed = redeemed.unwrap();
        let token = redeemed["token"].as_str().unwrap().to_owned();
        let account = redeemed["account"].as_str().unwrap().to_owned();
        send(
            Method::POST,
            "/api/prelogin".into(),
            None,
            json(serde_json::json!({ "address": "okapi-member.wombat-hall" })),
        )
        .await;
        let (status, signed_in) = send(
            Method::POST,
            "/api/login".into(),
            None,
            json(serde_json::json!({
                "address": "okapi-member.wombat-hall",
                "login_key": login_key,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let phone = signed_in.unwrap()["token"].as_str().unwrap().to_owned();
        let wrong_key = b64(&[0x77; 32]);
        let (status, _) = send(
            Method::POST,
            "/api/login".into(),
            None,
            json(serde_json::json!({
                "address": "okapi-member.wombat-hall",
                "login_key": wrong_key,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            Method::POST,
            "/api/name".into(),
            Some(phone.clone()),
            json(serde_json::json!({ "login_key": login_key, "name": "numbat-renamed" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        // Add a device (V3 Phase 42): the member's phone makes a pairing with the key
        // slots sealed under its one-time key; the new device gets them.
        let device_payload = b64(b"Device-Pairing-Slots-Kiwi");
        let (status, device_pairing) = send(
            Method::POST,
            "/api/pairings".into(),
            Some(phone.clone()),
            json(serde_json::json!({ "payload": device_payload, "login_key": login_key })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let device_pairing = device_pairing.unwrap()["secret"]
            .as_str()
            .unwrap()
            .to_owned();
        let (status, _) = send(
            Method::POST,
            "/api/pair".into(),
            None,
            json(serde_json::json!({ "secret": device_pairing })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (_, read) = send(
            Method::GET,
            "/api/bundle".into(),
            Some(phone.clone()),
            Body::empty(),
        )
        .await;
        let rev = read.unwrap()["rev"].clone();
        let new_bundle = b64(b"New-Bundle-Ciphertext-Emu");
        let (status, _) = send(
            Method::POST,
            "/api/password".into(),
            Some(phone.clone()),
            json(serde_json::json!({
                "login_key": login_key,
                "new": {
                    "login_key": b64(&[0x5a; 32]),
                    "salt": b64(b"New-Salt-Bilby-1"),
                    "kdf": { "memory_kib": 19456, "iterations": 2 },
                    "bundle": new_bundle,
                },
                "rev": rev,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let owner_payload = b64(b"Owner-Pairing-Slots-Takahe");
        let (_, pairing) = send(
            Method::POST,
            "/api/pairings".into(),
            Some(library.clone()),
            json(serde_json::json!({ "payload": owner_payload })),
        )
        .await;
        let pairing = pairing.unwrap()["secret"].as_str().unwrap().to_owned();
        let (_, paired) = send(
            Method::POST,
            "/api/pair".into(),
            None,
            json(serde_json::json!({ "secret": pairing })),
        )
        .await;
        let owner_phone = paired.unwrap()["token"].as_str().unwrap().to_owned();
        let id = "5e".repeat(16);
        let mut blob = vec![0, 2, 0, 0];
        blob.extend_from_slice(&[0; 12]);
        blob.extend_from_slice(b"Blob-Body-Ciphertext");
        for path in ["manifest", "p/0"] {
            let (status, _) = send(
                Method::PUT,
                format!("/api/pub/{id}/{path}"),
                Some(library.clone()),
                Body::from(blob.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        send(
            Method::GET,
            format!("/api/pub/{id}/manifest"),
            Some(token.clone()),
            Body::empty(),
        )
        .await;
        let record = b64(b"Record-Ciphertext");
        let (status, _) = send(
            Method::POST,
            "/api/sync".into(),
            Some(owner_phone.clone()),
            json(serde_json::json!({
                "records": [{ "kind": "p", "id": "Record-Id-Okapi", "data": record }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The restore of the library's sealed backup into the member's account.
        let restored = b64(b"Restored-Personal-Record-Weka");
        let (status, _) = send(
            Method::POST,
            format!("/api/library/accounts/{account}/restore"),
            Some(library.clone()),
            json(serde_json::json!({
                "records": [{ "id": "Restored-Id-Kakapo", "data": restored }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let app = app.clone();
        let synced = app
            .oneshot(
                Request::builder()
                    .uri("/api/sync?since=0")
                    .header(header::HOST, "localhost:8743")
                    .header(header::AUTHORIZATION, format!("Bearer {library}"))
                    .header("x-shelfgauge-account", account.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(synced.status(), StatusCode::OK);
        send(
            Method::GET,
            "/api/library/accounts".into(),
            Some(library.clone()),
            Body::empty(),
        )
        .await;
        // The catalog (Phase 31): a chunk and a thumbnail uploaded by the library, read
        // by a member's device, a request record, the pending check, a deletion.
        let cover = format!("t/{}", "c0".repeat(16));
        let mut catalog_blob = vec![0, 3, 0, 0];
        catalog_blob.extend_from_slice(&[0; 12]);
        catalog_blob.extend_from_slice(b"Catalog-Ciphertext-Quoll");
        for path in ["c/0", cover.as_str()] {
            let (status, _) = send(
                Method::PUT,
                format!("/api/catalog/{path}"),
                Some(library.clone()),
                Body::from(catalog_blob.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (status, _) = send(
            Method::GET,
            format!("/api/catalog/{cover}"),
            Some(token.clone()),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        send(
            Method::POST,
            "/api/sync".into(),
            Some(token.clone()),
            json(serde_json::json!({
                "records": [{ "kind": "book_request", "id": "Request-Id-Bilby", "data": record }]
            })),
        )
        .await;
        let (status, _) = send(
            Method::GET,
            "/api/library/pending".into(),
            Some(library.clone()),
            Body::empty(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        send(
            Method::DELETE,
            format!("/api/catalog/{cover}"),
            Some(library.clone()),
            Body::empty(),
        )
        .await;

        // Failures: a wrong token, a reused pairing secret, a missing publication.
        send(
            Method::GET,
            "/api/pub".into(),
            Some("Wrong-Token-Numbat".into()),
            Body::empty(),
        )
        .await;
        send(
            Method::POST,
            "/api/pair".into(),
            None,
            json(serde_json::json!({ "secret": pairing })),
        )
        .await;
        let (status, _) = send(
            Method::POST,
            "/api/pair".into(),
            None,
            json(serde_json::json!({ "secret": pairing })),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        send(
            Method::GET,
            format!("/api/pub/{}/p/9", "7a".repeat(16)),
            Some(token.clone()),
            Body::empty(),
        )
        .await;
        send(Method::GET, format!("/r/{id}"), None, Body::empty()).await;
        send(
            Method::DELETE,
            format!("/api/pub/{id}"),
            Some(library.clone()),
            Body::empty(),
        )
        .await;

        let log = capture.text();
        for event in [
            "library created",
            "member invite created",
            "invite redeemed",
            "signed in",
            "failed sign-in",
            "password changed",
            "device paired",
            "publication deleted",
        ] {
            assert!(log.contains(event), "{event}: {log}");
        }
        assert!(
            log.contains("/api/pub/{id}/{*blob}"),
            "route templates: {log}"
        );
        assert!(
            log.contains("/api/catalog/{*path}"),
            "route templates: {log}"
        );
        assert!(log.contains("library"), "{log}");
        assert!(log.contains("account"), "{log}");
        let blob_text = String::from_utf8_lossy(&blob).into_owned();
        for secret in [
            library.as_str(),
            token.as_str(),
            phone.as_str(),
            owner_phone.as_str(),
            invite.as_str(),
            invite_secret.as_str(),
            invite_id.as_str(),
            payload.as_str(),
            pairing.as_str(),
            library_id.as_str(),
            owner_id.as_str(),
            account.as_str(),
            login_key.as_str(),
            wrong_key.as_str(),
            salt.as_str(),
            bundle.as_str(),
            new_bundle.as_str(),
            device_payload.as_str(),
            device_pairing.as_str(),
            owner_payload.as_str(),
            restored.as_str(),
            "Restored-Id-Kakapo",
            "wombat-hall",
            "quokka-admin",
            "okapi-member",
            "numbat-renamed",
            name.as_str(),
            id.as_str(),
            "7a7a7a7a",
            "Wrong-Token-Numbat",
            "Blob-Body-Ciphertext",
            record.as_str(),
            "Record-Id-Okapi",
            "Request-Id-Bilby",
            "c0c0c0c0",
            "Catalog-Ciphertext-Quoll",
            blob_text.as_str(),
            "198.51.100",
        ] {
            assert!(!log.contains(secret), "{secret:?} in {log}");
        }
    }
}

/// A request refused by `Host` is logged once per name, the name escaped, without the
/// client's address; further refusals of the same name only at debug level.
#[tokio::test]
async fn hub_host_refusals_are_logged_once_per_name() {
    use shelfgauge::hub::config::HubConfig;
    use shelfgauge::hub::{Hub, HubState};

    drop(Capture::default().dispatch("off", LogFormat::Text, false));
    let data = tempfile::tempdir().unwrap();
    let hub = Hub::with_config(data.path(), HubConfig::default()).unwrap();
    let app = common::from_peer(
        shelfgauge::hub::router(HubState::new(hub)),
        "198.51.100.77:40000",
    );
    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=info",
        LogFormat::Text,
        false,
    ));
    let long = format!("{}.example", "x".repeat(400));
    for host in [
        "odd\"\tname.example",
        "odd\"\tname.example",
        "other.example",
        &long,
    ] {
        let request = Request::builder()
            .uri("/api/info")
            .header(header::HOST, host)
            .header("x-forwarded-for", "203.0.113.9")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let log = capture.text();
    let refusals = log
        .matches("rejected a request with an unknown Host")
        .count();
    assert_eq!(refusals, 3, "once per name:\n{log}");
    assert!(
        log.contains(&format!("\"{}\")", "x".repeat(253))),
        "cut:\n{log}"
    );
    assert!(!log.contains(&"x".repeat(254)), "cut:\n{log}");
    assert!(
        log.contains(r#"host=Some("odd\"\tname.example")"#),
        "the name is escaped:\n{log}"
    );
    assert!(log.contains("other.example"), "{log}");
    assert!(log.contains("allowed_hosts"), "{log}");
    for address in ["198.51.100.77", "203.0.113.9"] {
        assert!(!log.contains(address), "{address} logged:\n{log}");
    }
}

/// Phase 41: the operator's actions are logged by internal number only; their reasons,
/// the hub's notice and the account's address never reach the journal (they may name
/// a person), and a refused change of a suspended library logs no secret either.
#[tokio::test]
async fn operator_reasons_and_addresses_are_never_logged() {
    use shelfgauge::hub::config::{HubConfig, Registration};
    use shelfgauge::hub::{Hub, HubState};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=debug",
        LogFormat::Text,
        false,
    ));
    let data = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.libraries.registration = Registration::Open;
    config.libraries.registration_pow = 0;
    let hub = Hub::with_config(data.path(), config).unwrap();
    let state = HubState::new(hub);
    let app = common::local(shelfgauge::hub::router(state.clone()));
    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/libraries")
                .header(header::HOST, "localhost:8743")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"handle":"secrethandle","owner_name":"ownername"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let body = created.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = json["token"].as_str().unwrap().to_owned();
    let h = state.hub();
    let now = shelfgauge::annotations::now();
    let id = h.libraries().unwrap()[0].id;
    h.set_library_suspended(id, true, "reason-marker-1", now)
        .unwrap();
    h.set_hub_notice(Some("notice-marker-2"), now).unwrap();
    let owner = h.account("ownername", "secrethandle").unwrap().unwrap();
    assert!(
        h.set_account_suspended(&owner, true, "reason-marker-3", now)
            .is_err()
    );
    let own = shelfgauge::hub::LibraryQuotas {
        max_bytes: Some(1 << 20),
        max_publications: None,
    };
    h.set_library_quotas_by_operator(id, &own, "reason-marker-4", now)
        .unwrap();
    let refused = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/api/library")
                .header(header::HOST, "localhost:8743")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    h.delete_library_by_operator(id, "reason-marker-5", false, now)
        .unwrap();
    let log = capture.text();
    assert!(
        log.contains("library state changed by the operator"),
        "{log}"
    );
    assert!(log.contains(&format!("library={id}")), "{log}");
    for secret in [
        "reason-marker",
        "notice-marker",
        "secrethandle",
        "ownername",
        token.as_str(),
    ] {
        assert!(!log.contains(secret), "{secret} logged:\n{log}");
    }
}

/// V3 Phase 44: a registration's challenge, its nonces and the client's network,
/// the handle and the operator's reasons for the deny list and a pause never reach
/// the journal.
#[tokio::test]
async fn registration_challenges_and_networks_are_never_logged() {
    use base64::Engine as _;
    use shelfgauge::hub::config::{HubConfig, Registration};
    use shelfgauge::hub::{Hub, HubState};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=trace",
        LogFormat::Text,
        false,
    ));
    let data = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.libraries.registration = Registration::Open;
    config.libraries.registration_pow = 4;
    config.server.trusted_proxies = vec!["127.0.0.1".into()];
    let hub = Hub::with_config(data.path(), config).unwrap();
    let state = HubState::new(hub);
    let h = state.hub();
    let now = shelfgauge::annotations::now();
    h.set_denied("203.0.113.0/24", true, "reason-marker-1", now)
        .unwrap();
    h.set_registration_pause(Some(now + 1), "reason-marker-2", now)
        .unwrap();
    h.set_registration_pause(None, "reason-marker-3", now)
        .unwrap();
    let app = common::local(shelfgauge::hub::router(state.clone()));
    let request = |method: Method, uri: &str, body: Body| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost:8743")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", "198.51.100.77")
            .body(body)
            .unwrap()
    };
    let answer = app
        .clone()
        .oneshot(request(
            Method::GET,
            "/api/libraries/challenge",
            Body::empty(),
        ))
        .await
        .unwrap();
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let challenge = json["challenge"].as_str().unwrap().to_owned();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&challenge)
        .unwrap();
    let nonces = shelfgauge_core::pow::solve(&bytes, 4).unwrap();
    let nonce_text = serde_json::to_string(&nonces).unwrap();
    let body = format!(
        r#"{{"handle":"secrethandle","owner_name":"ownername","challenge":"{challenge}","nonces":{nonce_text}}}"#
    );
    let created = app
        .oneshot(request(Method::POST, "/api/libraries", Body::from(body)))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let log = capture.text();
    assert!(log.contains("library created"), "{log}");
    for secret in [
        challenge.as_str(),
        &challenge[..12],
        nonce_text.as_str(),
        "198.51.100",
        "203.0.113",
        "secrethandle",
        "reason-marker",
    ] {
        assert!(!log.contains(secret), "{secret} logged:\n{log}");
    }
}

/// At start, a hub on loopback says what a reverse proxy or ngrok in front of it needs.
#[test]
fn hub_start_hints_name_the_missing_settings() {
    use shelfgauge::hub::config::HubConfig;

    let hints = |edit: fn(&mut HubConfig)| {
        let mut config = HubConfig::default();
        edit(&mut config);
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch(
            "shelfgauge=info",
            LogFormat::Text,
            false,
        ));
        shelfgauge::hub::log_start_hints(&config);
        capture.text()
    };
    let default = hints(|_| {});
    assert!(
        default.contains("add its host name to `[server] allowed_hosts`"),
        "{default}"
    );
    assert!(!default.contains("trusted_proxies"), "{default}");
    let proxied = hints(|c| c.server.allowed_hosts = vec!["hub.example.org".into()]);
    assert_eq!(proxied, "", "nothing is missing");
    let untrusted = hints(|c| {
        c.server.allowed_hosts = vec!["hub.example.org".into()];
        c.server.trusted_proxies.clear();
    });
    assert!(
        untrusted.contains("`[server] trusted_proxies` is empty"),
        "{untrusted}"
    );
    let public = hints(|c| c.server.bind = "0.0.0.0".parse().unwrap());
    assert_eq!(public, "", "no proxy on this machine is assumed");
}

#[tokio::test]
async fn hub_account_secrets_are_never_logged_by_the_library() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use common::hub::{Lib, TestHub, pairing_link};

    drop(Capture::default().dispatch("off", LogFormat::Text, false));
    for format in [LogFormat::Text, LogFormat::Json] {
        let hub = TestHub::start().await;
        let home = Lib::new(&hub.url, "Home library");
        let invite = hub.invite();
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", format, false));

        home.create_library(&invite).await;
        let pair = home.post("/profile/devices", &[("action", "pair")]).await;
        let (pairing, key) = pairing_link(&pair.body, &hub.url);
        home.get("/profile/devices").await;
        home.get("/settings/hub").await;
        let book = home.book("book.txt");
        home.json(
            &format!("/book/{book}/annotations"),
            serde_json::json!({ "block": "b2" }),
        )
        .await;
        assert_eq!(home.publish(book).await, "published");
        let shelf = home.shelf();
        let publication = shelf[0].publication.unwrap().to_string();
        let book_key = shelf[0].book_key.clone().unwrap();
        home.get(&format!("/book/{book}")).await;
        home.bookmark(book, "b3").await;
        // An invite, a member redeeming it, a password reset, the owner's password.
        let (member, secret, one_time) = home.invite_someone(&hub, "Grandma").await;
        let redeemed = hub.redeem(&secret, &one_time, "grandma-okapi").await;
        home.sync().await;
        let (reset, reset_key) = home.invite_link(&hub, member, "reset").await;
        let password = "Correct-Horse-Wombat-77";
        let set = home
            .post(
                "/profile/devices",
                &[
                    ("action", "password"),
                    ("password", password),
                    ("repeat", password),
                ],
            )
            .await;
        assert_eq!(set.status, StatusCode::SEE_OTHER, "{}", set.body);
        home.post("/settings/hub", &[("action", "rotate")]).await;
        // The whole library on the Showcase: the catalog is built and uploaded, with a
        // book whose title would be noticed.
        std::fs::write(
            home.root().join("okapi.fb2"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook><description><title-info><book-title>Title-Quokka-Shelf</book-title></title-info></description><body><section><p>Text.</p></section></body></FictionBook>"#,
        )
        .unwrap();
        home.rescan();
        let opened = home.post("/showcase", &[("path", ""), ("open", "1")]).await;
        assert_eq!(opened.status, StatusCode::SEE_OTHER, "{}", opened.body);
        home.sync().await;
        assert_eq!(home.shelf_action(book, "remove").await, "removed");
        let catalog_key = home.value::<Vec<u8>>("SELECT catalog_key FROM hub_catalog");
        let index = rusqlite::Connection::open(home.library.db_path()).unwrap();
        let (title, content): (String, Vec<u8>) = index
            .query_row(
                "SELECT title, content_hash FROM books WHERE title = 'Title-Quokka-Shelf'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let book_id = shelfgauge_core::catalog::BookId::from_content_key(&content).to_string();
        // The member's device writes a personal note: the library keeps it sealed in
        // its backup.
        common::hub::push_personal(
            &hub,
            &redeemed.token,
            &redeemed.personal,
            "annotation",
            "Member-Note-Id-Tuatara",
            Some(serde_json::json!({ "note": "Member-Note-Text-Tuatara" })),
        )
        .await;
        home.sync().await;
        // The member asks for the book; the library serves the request.
        let member_key = shelfgauge::hub_client::keys::AccountKey::new(
            URL_SAFE_NO_PAD
                .decode(&redeemed.payload.account_key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        common::hub::push_record(
            &hub,
            &redeemed.token,
            &member_key,
            "book_request",
            &book_id,
            Some(serde_json::json!({
                "book": book_id, "reason": null, "state": "pending", "updated_at": 1,
            })),
        )
        .await;
        home.sync().await;

        let library = home.hub_library();
        let keys = {
            let conn = home.userdata.lock();
            shelfgauge::hub_client::store::library_keys(&conn).unwrap()
        };
        let owner = home.account().unwrap();
        let log = capture.text();
        for event in [
            "library created on the hub",
            "book published to the hub",
            "hub invite created",
            "hub password set",
            "library key changed",
            "synced with the hub",
            "showcase folder changed",
            "catalog uploaded to the hub",
            "requests answered",
        ] {
            assert!(log.contains(event), "{event}: {log}");
        }
        let b64 = |b: &[u8]| URL_SAFE_NO_PAD.encode(b);
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let personal = owner.personal.clone().expect("made at the first sync");
        let backup = {
            let account: shelfgauge::hub::AccountId = redeemed.account.parse().unwrap();
            shelfgauge::hub_client::backup::records(&home.userdata.lock(), &account).unwrap()
        };
        assert_eq!(backup.len(), 1, "the member's note is in the backup");
        let mut secrets = vec![
            library.token.as_str().to_owned(),
            owner
                .device
                .as_ref()
                .expect("this computer is a device")
                .1
                .as_str()
                .to_owned(),
            library.library_id.to_string(),
            owner.account.unwrap().to_string(),
            b64(owner.key.as_bytes()),
            b64(personal.key.as_bytes()),
            hex(personal.key.as_bytes()),
            backup[0].0.clone(),
            b64(&backup[0].1),
            b64(redeemed.personal.key.as_bytes()),
            "Member-Note-Text-Tuatara".to_owned(),
            key.clone(),
            pairing.clone(),
            invite.clone(),
            secret.clone(),
            b64(one_time.as_bytes()),
            reset.clone(),
            b64(reset_key.as_bytes()),
            redeemed.account.clone(),
            redeemed.payload.account_key.clone(),
            publication.clone(),
            b64(book_key.as_bytes()),
            hex(book_key.as_bytes()),
            password.to_owned(),
            "grandma-okapi".to_owned(),
            "grandma-okapi.home".to_owned(),
            b64(&catalog_key),
            hex(&catalog_key),
            title.clone(),
            book_id.clone(),
        ];
        for (_, key) in &keys {
            secrets.push(b64(key.as_bytes()));
            secrets.push(hex(key.as_bytes()));
        }
        for secret in &secrets {
            assert!(
                !log.contains(secret.as_str()),
                "{format:?} log contains {secret:?}:\n{log}"
            );
        }
    }
}

#[tokio::test]
async fn recovery_codes_their_keys_and_copies_are_never_logged() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use common::hub::{Lib, TestHub};
    use shelfgauge_core::recovery::RecoveryCode;

    drop(Capture::default().dispatch("off", LogFormat::Text, false));
    let b64 = |b: &[u8]| URL_SAFE_NO_PAD.encode(b);
    for format in [LogFormat::Text, LogFormat::Json] {
        let hub = TestHub::start().await;
        let home = Lib::new(&hub.url, "Home library");
        let invite = hub.invite();
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("trace", format, false));
        home.create_library(&invite).await;
        let (member, secret, one_time) = home.invite_someone(&hub, "Grandma").await;
        let redeemed = hub.redeem(&secret, &one_time, "grandma-numbat").await;
        home.sync().await;
        let account_key = shelfgauge::hub_client::keys::AccountKey::new(
            URL_SAFE_NO_PAD
                .decode(&redeemed.payload.account_key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        // A recovery code: the hub's copy, then trusted to the library.
        let code = RecoveryCode::from_random([0x5a; 17]);
        let keys = code.keys();
        let sealed = b64(b"Recovery-Copy-Ciphertext-Numbat");
        let (status, body) = hub
            .api(
                Method::PUT,
                "recovery",
                Some(&redeemed.token),
                Some(serde_json::json!({
                    "password": b64(&[1; 32]),
                    "recovery": { "login_key": b64(&keys.login_key), "sealed": sealed, "generations": [1] },
                    "rev": 0,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        common::hub::push_record(
            &hub,
            &redeemed.token,
            &account_key,
            "recovery_code",
            "code",
            Some(serde_json::json!({ "code": code.grouped(), "updated_at": 1 })),
        )
        .await;
        home.sync().await;
        // The reset link carries the trusted code.
        let (reset, reset_key) = home.invite_link(&hub, member, "reset").await;
        // The recovery page: a wrong code, the copy, a new password.
        let address = "grandma-numbat.home";
        let wrong = RecoveryCode::from_random([0x5b; 17]).keys();
        hub.api(
            Method::POST,
            "recover/open",
            None,
            Some(serde_json::json!({ "address": address, "login_key": b64(&wrong.login_key) })),
        )
        .await;
        let (status, _) = hub
            .api(
                Method::POST,
                "recover/open",
                None,
                Some(serde_json::json!({ "address": address, "login_key": b64(&keys.login_key) })),
            )
            .await;
        let _ = status;
        let (status, recovered) = hub
            .api(
                Method::POST,
                "recover",
                None,
                Some(serde_json::json!({
                    "address": address,
                    "login_key": b64(&keys.login_key),
                    "password": common::hub::password_body(4, &account_key),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{recovered}");
        // The admin deletes the member (pending): the date is logged, not the person.
        home.post(
            &format!("/settings/profiles/{member}/delete"),
            &[("name", "Grandma")],
        )
        .await;
        let log = capture.text();
        for event in [
            "recovery code changed",
            "failed recovery",
            "recovered with the code",
            "member marked for deletion",
            "hub account deletion scheduled",
        ] {
            assert!(log.contains(event), "{event}: {log}");
        }
        let secrets = [
            code.as_str().to_owned(),
            code.grouped(),
            b64(&keys.login_key),
            b64(&keys.wrapping_key),
            b64(&wrong.login_key),
            sealed.clone(),
            reset.clone(),
            b64(reset_key.as_bytes()),
            recovered["token"].as_str().unwrap().to_owned(),
            address.to_owned(),
            "grandma-numbat".to_owned(),
        ];
        for secret in &secrets {
            assert!(
                !log.contains(secret.as_str()),
                "{format:?} log contains {secret:?}:\n{log}"
            );
        }
    }
}

/// V3 Phase 48: a looked-up address is never logged (a found library only by its
/// number, an unknown one not at all), nor the card's text or the published keys.
#[tokio::test]
async fn looked_up_addresses_cards_and_keys_are_never_logged() {
    use shelfgauge::hub::config::{HubConfig, Registration};
    use shelfgauge::hub::{Hub, HubState};
    use shelfgauge_core::card::{Card, KeySet, SignedJson};
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=trace",
        LogFormat::Text,
        false,
    ));
    let data = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.libraries.registration = Registration::Open;
    config.libraries.registration_pow = 0;
    let state = HubState::new(Hub::with_config(data.path(), config).unwrap());
    let app = common::local(shelfgauge::hub::router(state.clone()));
    let call = |method: Method, uri: &str, token: Option<&str>, body: String| {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost:8743")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let app = app.clone();
        let request = request.body(Body::from(body)).unwrap();
        async move {
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }
    };
    let (status, created) = call(
        Method::POST,
        "/api/libraries",
        None,
        r#"{"handle":"secretlibrary","owner_name":"ownername"}"#.into(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str().unwrap().to_owned();
    let library = created["library"].as_str().unwrap().to_owned();
    let (_, pairing) = call(
        Method::POST,
        "/api/pairings",
        Some(&token),
        r#"{"payload":"c2xvdHM"}"#.into(),
    )
    .await;
    let secret = pairing["secret"].as_str().unwrap().to_owned();
    let (_, paired) = call(
        Method::POST,
        "/api/pair",
        None,
        format!(r#"{{"secret":"{secret}"}}"#),
    )
    .await;
    let device = paired["token"].as_str().unwrap().to_owned();

    let signing = SigningKey::from_seed([3; 32]);
    let keys = KeySet::of(
        1,
        &SealKey::from_seed([1; 32]),
        &MailKey::from_seed([2; 32]),
        &signing,
    );
    let keys_json = serde_json::to_string(&keys).unwrap();
    let (status, _) = call(
        Method::PUT,
        "/api/library/keys",
        Some(&token),
        format!(r#"{{"keys":{keys_json}}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let card = Card {
        at: 1,
        generation: 1,
        handle: "secretlibrary".into(),
        hub: "localhost:8743".into(),
        library: library.clone(),
        mode: "closed".into(),
        name: "cardname-marker".into(),
        description: "carddescription-marker".into(),
        ..Card::default()
    };
    let signed = serde_json::to_string(&SignedJson::from(&card.sign(&signing))).unwrap();
    let (status, _) = call(Method::PUT, "/api/library/card", Some(&token), signed).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for address in [
        "secretlibrary",
        "@secretlibrary",
        "unknownmarker",
        "olga.secretlibrary",
    ] {
        call(
            Method::POST,
            "/api/lookup",
            Some(&device),
            format!(r#"{{"address":"{address}"}}"#),
        )
        .await;
    }
    let log = capture.text();
    assert!(log.contains("library looked up"), "{log}");
    assert!(log.contains("library card published"), "{log}");
    for secret in [
        "secretlibrary",
        "unknownmarker",
        "olga",
        "cardname-marker",
        "carddescription-marker",
        library.as_str(),
        &keys_json[20..40],
        device.as_str(),
    ] {
        assert!(!log.contains(secret), "{secret} logged:\n{log}");
    }
}

/// The mailbox (V3 Phase 49): a write logs nothing of the library written to (the
/// request span names the sender's account: both would be the mail graph); tokens,
/// their hashes, record ids, ids and addresses are never logged.
#[tokio::test]
async fn mailbox_records_and_tokens_are_never_logged() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest, Sha256};
    use shelfgauge::hub::config::{HubConfig, Registration};
    use shelfgauge::hub::{Hub, HubState};
    use shelfgauge_core::card::KeySet;
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    use shelfgauge_core::mailbox::{ACCESS_REQUEST, Envelope, seal};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=trace",
        LogFormat::Text,
        false,
    ));
    let data = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.libraries.registration = Registration::Open;
    config.libraries.registration_pow = 0;
    config.libraries.probation_days = 0;
    config.lending.outsiders = true;
    let state = HubState::new(Hub::with_config(data.path(), config).unwrap());
    let app = common::local(shelfgauge::hub::router(state.clone()));
    let call = |method: Method, uri: String, token: Option<String>, body: String| {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost:8743")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let app = app.clone();
        let request = request.body(Body::from(body)).unwrap();
        async move {
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }
    };
    let mut libraries = Vec::new();
    for handle in ["targetlibrary", "senderlibrary"] {
        let (status, created) = call(
            Method::POST,
            "/api/libraries".into(),
            None,
            format!(r#"{{"handle":"{handle}","owner_name":"ownername"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        libraries.push((
            created["token"].as_str().unwrap().to_owned(),
            created["library"].as_str().unwrap().to_owned(),
            created["owner"].as_str().unwrap().to_owned(),
        ));
    }
    let (target_token, target_id, _) = libraries[0].clone();
    let (sender_token, _, sender_account) = libraries[1].clone();
    let (_, pairing) = call(
        Method::POST,
        "/api/pairings".into(),
        Some(sender_token),
        r#"{"payload":"c2xvdHM"}"#.into(),
    )
    .await;
    let secret = pairing["secret"].as_str().unwrap().to_owned();
    let (_, paired) = call(
        Method::POST,
        "/api/pair".into(),
        None,
        format!(r#"{{"secret":"{secret}"}}"#),
    )
    .await;
    let device = paired["token"].as_str().unwrap().to_owned();
    let seal_key = SealKey::from_seed([1; 32]);
    let keys = KeySet::of(
        1,
        &seal_key,
        &MailKey::from_seed([2; 32]),
        &SigningKey::from_seed([3; 32]),
    );
    let keys_json = serde_json::to_string(&keys).unwrap();
    let (status, _) = call(
        Method::PUT,
        "/api/library/keys".into(),
        Some(target_token.clone()),
        format!(r#"{{"keys":{keys_json}}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // It takes requests (V3 Phase 50).
    let card = shelfgauge_core::card::Card {
        at: 1,
        generation: 1,
        handle: "targetlibrary".into(),
        hub: "localhost:8743".into(),
        library: target_id.clone(),
        mode: "on_request".into(),
        ..Default::default()
    }
    .sign(&SigningKey::from_seed([3; 32]));
    let (status, answer) = call(
        Method::PUT,
        "/api/library/card".into(),
        Some(target_token.clone()),
        serde_json::to_string(&shelfgauge_core::card::SignedJson::from(&card)).unwrap(),
    )
    .await;
    assert!(status.is_success(), "{answer}");

    let bytes = |hex: &str| -> [u8; 16] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    };
    let (library, sender) = (bytes(&target_id), bytes(&sender_account));
    let record_id = "recordidmarker";
    let envelope = Envelope {
        kind: ACCESS_REQUEST,
        library: &library,
        sender: &sender,
        record_id,
        between_hubs: false,
    };
    let sealed = seal(&seal_key.public(), 1, &envelope, b"may I?", [4; 32]).unwrap();
    let reply_token = "replytokenmarker".repeat(3);
    let reply_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(reply_token.as_bytes()));
    let (status, answer) = call(
        Method::POST,
        "/api/mailbox".into(),
        Some(device.clone()),
        serde_json::json!({
            "library": target_id, "kind": ACCESS_REQUEST, "id": record_id,
            "data": URL_SAFE_NO_PAD.encode(&sealed), "reply": reply_hash,
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = call(
        Method::GET,
        "/api/library/mailbox".into(),
        Some(target_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        Method::POST,
        "/api/reply".into(),
        Some(reply_token.clone()),
        r#"{"id":"replyidmarker","data":"c2VhbGVk"}"#.into(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The library keeps, lists and releases the tokens given to it (V3 Phase 50).
    for (method, uri, body) in [
        (Method::GET, "/api/library/reply-tokens", String::new()),
        (
            Method::POST,
            "/api/library/reply-tokens/keep",
            format!(r#"{{"hashes":["{reply_hash}"]}}"#),
        ),
        (Method::GET, "/api/library/read-tokens", String::new()),
    ] {
        let (status, answer) = call(method, uri.into(), Some(target_token.clone()), body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    let read_hash = URL_SAFE_NO_PAD.encode([9; 32]);
    let (status, _) = call(
        Method::PUT,
        format!("/api/library/read-tokens/{read_hash}"),
        Some(target_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        Method::PUT,
        format!("/api/library/blocks/{sender_account}"),
        Some(target_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        Method::POST,
        "/api/library/reply-tokens/release".into(),
        Some(target_token.clone()),
        format!(r#"{{"hashes":["{reply_hash}"]}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A person granted access reads the audience catalog with the read token alone
    // (V3 Phase 51): the log names the library's number, never the token.
    let read_token = "readtokenmarker".repeat(3);
    let audience_hash = URL_SAFE_NO_PAD.encode(Sha256::digest(read_token.as_bytes()));
    let (status, _) = call(
        Method::PUT,
        format!("/api/library/read-tokens/{audience_hash}"),
        Some(target_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut blob = vec![0, 3, 0, 0];
    blob.extend_from_slice(&[7; 40]);
    let request = Request::put("/api/catalog/a/index")
        .header(header::HOST, "localhost:8743")
        .header(header::AUTHORIZATION, format!("Bearer {target_token}"))
        .body(Body::from(blob))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let (status, _) = call(
        Method::GET,
        "/api/audience/index".into(),
        Some(read_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A person granted access asks for a book, and reads the copy shared with them
    // (V3 Phase 52): neither the request's id, nor the publication, nor the token.
    let (status, _) = call(
        Method::DELETE,
        format!("/api/library/blocks/{sender_account}"),
        Some(target_token.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let book_record = "bookrecordmarker";
    let book_envelope = Envelope {
        kind: shelfgauge_core::mailbox::BOOK_REQUEST,
        library: &library,
        sender: &sender,
        record_id: book_record,
        between_hubs: false,
    };
    let book_sealed = seal(&seal_key.public(), 1, &book_envelope, b"that one", [5; 32]).unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/mailbox".into(),
        Some(device.clone()),
        serde_json::json!({
            "library": target_id, "kind": "book_request", "id": book_record,
            "data": URL_SAFE_NO_PAD.encode(&book_sealed),
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let lent_id = "5e".repeat(16);
    let header = shelfgauge_core::publication::KeyHeader {
        library: target_id.clone(),
        key_scope: "audience".into(),
        key_owner: target_id.clone(),
        key_id: 1,
        book_key: "c2VhbGVk".into(),
    }
    .encode();
    let mut manifest = vec![0, 2];
    manifest.extend_from_slice(&(header.len() as u16).to_be_bytes());
    manifest.extend_from_slice(&header);
    manifest.extend_from_slice(&[7; 44]);
    let request = Request::put(format!("/api/pub/{lent_id}/manifest?share=2"))
        .header(header::HOST, "localhost:8743")
        .header(header::AUTHORIZATION, format!("Bearer {target_token}"))
        .body(Body::from(manifest))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let request = Request::get(format!("/api/lent/{lent_id}/manifest"))
        .header(header::HOST, "localhost:8743")
        .header(header::AUTHORIZATION, format!("Bearer {read_token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The operator pauses mail (V3 Phase 56): a refused write and the day's counters
    // written log neither the reason nor anything of the record.
    let now = state.now();
    state
        .hub()
        .set_mail_pause(Some(now + 600), "pausereasonmarker", now)
        .unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/mailbox".into(),
        Some(device.clone()),
        serde_json::json!({
            "library": target_id, "kind": ACCESS_REQUEST, "id": "pausedrecordmarker",
            "data": URL_SAFE_NO_PAD.encode(&sealed),
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
    assert_eq!(answer["error"], "mail_paused");
    state.write_status().unwrap();

    let log = capture.text();
    for line in [
        "mailbox record written",
        "mailbox pulled",
        "reply record written",
        "an account blocked",
        "reply tokens kept",
        "reply tokens released",
        "audience catalog read",
        "shared copy read",
    ] {
        assert!(log.contains(line), "{line} missing:\n{log}");
    }
    // The target is library 1, the sender library 2: the write names only the sender.
    let written = (log.lines())
        .filter(|l| l.contains("mailbox record written"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(written.contains("library=2"), "{written}");
    assert!(!written.contains("library=1"), "{written}");
    for secret in [
        "targetlibrary",
        "senderlibrary",
        "ownername",
        record_id,
        "replyidmarker",
        "replytokenmarker",
        "pausereasonmarker",
        "pausedrecordmarker",
        book_record,
        lent_id.as_str(),
        reply_hash.as_str(),
        read_hash.as_str(),
        "readtokenmarker",
        audience_hash.as_str(),
        target_id.as_str(),
        sender_account.as_str(),
        device.as_str(),
        &target_token,
    ] {
        assert!(!log.contains(secret), "{secret} logged:\n{log}");
    }
}

/// Letters (V3 Phase 53): a delivery logs the sender's library number only, never the
/// recipient; addresses, letter ids, texts, mail keys and account ids are never logged.
#[tokio::test]
async fn letters_addresses_and_mail_keys_are_never_logged() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use shelfgauge::hub::config::{HubConfig, Registration};
    use shelfgauge::hub::{Hub, HubState};
    use shelfgauge_core::card::KeySet;
    use shelfgauge_core::crypto::{MailKey, SealKey, SigningKey};
    use shelfgauge_core::mail::{Envelope, From, Letter, mail_key, seal};

    let capture = Capture::default();
    let _log = tracing::dispatcher::set_default(&capture.dispatch(
        "shelfgauge=trace",
        LogFormat::Text,
        false,
    ));
    let data = tempfile::tempdir().unwrap();
    let mut config = HubConfig::default();
    config.libraries.registration = Registration::Open;
    config.libraries.registration_pow = 0;
    config.libraries.probation_days = 0;
    let state = HubState::new(Hub::with_config(data.path(), config).unwrap());
    let app = common::local(shelfgauge::hub::router(state.clone()));
    let call = |method: Method, uri: String, token: Option<String>, body: String| {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost:8743")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let app = app.clone();
        let request = request.body(Body::from(body)).unwrap();
        async move {
            let answer = app.oneshot(request).await.unwrap();
            let status = answer.status();
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }
    };
    // Two libraries, each with its owner's device.
    let mut people = Vec::new();
    for (handle, owner) in [
        ("writerlibrary", "olgamarker"),
        ("readerlibrary", "ivanmarker"),
    ] {
        let (status, created) = call(
            Method::POST,
            "/api/libraries".into(),
            None,
            format!(r#"{{"handle":"{handle}","owner_name":"{owner}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let token = created["token"].as_str().unwrap().to_owned();
        let (_, pairing) = call(
            Method::POST,
            "/api/pairings".into(),
            Some(token.clone()),
            r#"{"payload":"c2xvdHM"}"#.into(),
        )
        .await;
        let secret = pairing["secret"].as_str().unwrap().to_owned();
        let (_, paired) = call(
            Method::POST,
            "/api/pair".into(),
            None,
            format!(r#"{{"secret":"{secret}"}}"#),
        )
        .await;
        people.push((
            token,
            created["library"].as_str().unwrap().to_owned(),
            created["owner"].as_str().unwrap().to_owned(),
            paired["token"].as_str().unwrap().to_owned(),
        ));
    }
    let (_, _, olga, olga_device) = people[0].clone();
    let (ivan_library_token, ivan_library, ivan, ivan_device) = people[1].clone();
    let olga_public = mail_key(&[1; 32]).public();
    let ivan_public = mail_key(&[2; 32]).public();
    for (device, public) in [(&olga_device, olga_public), (&ivan_device, ivan_public)] {
        let (status, _) = call(
            Method::PUT,
            "/api/mail/key".into(),
            Some(device.clone()),
            serde_json::json!({ "generation": 1, "public": URL_SAFE_NO_PAD.encode(public) })
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    // Ivan takes letters from Olga.
    call(
        Method::PUT,
        "/api/mail/settings".into(),
        Some(ivan_device.clone()),
        r#"{"mail_from":"contacts"}"#.into(),
    )
    .await;
    let (status, _) = call(
        Method::POST,
        "/api/mail/allow".into(),
        Some(ivan_device.clone()),
        format!(r#"{{"account":"{olga}"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, found) = call(
        Method::POST,
        "/api/lookup".into(),
        Some(olga_device.clone()),
        r#"{"address":"ivanmarker.readerlibrary"}"#.into(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{found}");

    let bytes = |hex: &str| -> [u8; 16] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    };
    let letter = |id: &str| Letter {
        id: id.into(),
        at: 1,
        from: From {
            name: "displaynamemarker".into(),
            extra: Default::default(),
        },
        text: "lettertextmarker".into(),
        attachments: vec![],
        auto: false,
        by_person: false,
        reply_to: None,
        quote: None,
        group: None,
        extra: Default::default(),
    };
    let (o, i) = (bytes(&olga), bytes(&ivan));
    let sealed = seal(
        &mail_key(&[1; 32]),
        &ivan_public,
        1,
        &Envelope {
            sender: &o,
            recipient: &i,
            between_hubs: false,
        },
        &letter("letteridmarker"),
        [4; 32],
    )
    .unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/mail".into(),
        Some(olga_device.clone()),
        serde_json::json!({
            "to": ivan, "id": "letteridmarker", "generation": 1, "from_generation": 1,
            "data": URL_SAFE_NO_PAD.encode(&sealed),
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = call(
        Method::GET,
        "/api/sync?since=0".into(),
        Some(ivan_device.clone()),
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A letter to Ivan's library and its reply.
    let keys = KeySet::of(
        1,
        &SealKey::from_seed([5; 32]),
        &MailKey::from_seed([6; 32]),
        &SigningKey::from_seed([7; 32]),
    );
    let (status, _) = call(
        Method::PUT,
        "/api/library/keys".into(),
        Some(ivan_library_token.clone()),
        format!(r#"{{"keys":{}}}"#, serde_json::to_string(&keys).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let card = shelfgauge_core::card::Card {
        at: 1,
        generation: 1,
        handle: "readerlibrary".into(),
        hub: "localhost:8743".into(),
        library: ivan_library.clone(),
        mode: "on_request".into(),
        ..Default::default()
    }
    .sign(&SigningKey::from_seed([7; 32]));
    call(
        Method::PUT,
        "/api/library/card".into(),
        Some(ivan_library_token.clone()),
        serde_json::to_string(&shelfgauge_core::card::SignedJson::from(&card)).unwrap(),
    )
    .await;
    // The library's software says it reads letters.
    call(
        Method::GET,
        "/api/library/pending?letters=1".into(),
        Some(ivan_library_token.clone()),
        String::new(),
    )
    .await;
    let lib = bytes(&ivan_library);
    let to_library = seal(
        &mail_key(&[1; 32]),
        &MailKey::from_seed([6; 32]).public(),
        1,
        &Envelope {
            sender: &o,
            recipient: &lib,
            between_hubs: false,
        },
        &letter("tolibrarymarker"),
        [5; 32],
    )
    .unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/mail".into(),
        Some(olga_device.clone()),
        serde_json::json!({
            "to": ivan_library, "library": true, "id": "tolibrarymarker", "generation": 1, "from_generation": 1,
            "data": URL_SAFE_NO_PAD.encode(&to_library),
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let reply = seal(
        &MailKey::from_seed([6; 32]),
        &olga_public,
        1,
        &Envelope {
            sender: &lib,
            recipient: &o,
            between_hubs: false,
        },
        &letter("replyletmarker"),
        [6; 32],
    )
    .unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/library/mail".into(),
        Some(ivan_library_token.clone()),
        serde_json::json!({
            "to": olga, "in_reply_to": "tolibrarymarker", "id": "replyletmarker",
            "generation": 1, "from_generation": 1, "data": URL_SAFE_NO_PAD.encode(&reply),
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // A group letter by Ivan's pass (V3 Phase 53.1): neither the pass nor its id is
    // logged.
    let pass = shelfgauge_core::group::pass_text(&shelfgauge_core::group::pass(&[8; 32], &i));
    let (status, answer) = call(
        Method::POST,
        "/api/mail/pass".into(),
        Some(ivan_device.clone()),
        serde_json::json!({ "pass": pass }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let copy = seal(
        &mail_key(&[1; 32]),
        &ivan_public,
        1,
        &Envelope {
            sender: &o,
            recipient: &i,
            between_hubs: false,
        },
        &letter("groupletmarker"),
        [7; 32],
    )
    .unwrap();
    let (status, answer) = call(
        Method::POST,
        "/api/mail/group".into(),
        Some(olga_device.clone()),
        serde_json::json!({
            "id": "groupletmarker", "from_generation": 1,
            "copies": [{ "to": ivan, "generation": 1, "pass": pass, "data": URL_SAFE_NO_PAD.encode(&copy) }],
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["copies"][0]["delivered_at"].is_number(), "{answer}");
    let (status, _) = call(
        Method::POST,
        "/api/mail/pass/revoke".into(),
        Some(ivan_device.clone()),
        serde_json::json!({ "pass": pass }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        Method::POST,
        "/api/mail/block".into(),
        Some(ivan_device.clone()),
        format!(r#"{{"account":"{olga}"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let log = capture.text();
    for line in [
        "letter delivered",
        "group letter delivered",
        "pass registered",
        "pass revoked",
        "letter to a library written",
        "library reply delivered",
        "person looked up",
    ] {
        assert!(log.contains(line), "{line} missing:\n{log}");
    }
    // Olga's library is 1, Ivan's 2: the delivery names only the sender's.
    let delivered = (log.lines())
        .filter(|l| l.contains("letter delivered"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(delivered.contains("library=1"), "{delivered}");
    assert!(!delivered.contains("library=2"), "{delivered}");
    let olga_key = URL_SAFE_NO_PAD.encode(olga_public);
    let ivan_key = URL_SAFE_NO_PAD.encode(ivan_public);
    for secret in [
        "olgamarker",
        "ivanmarker",
        "writerlibrary",
        "readerlibrary",
        "letteridmarker",
        "tolibrarymarker",
        "replyletmarker",
        "groupletmarker",
        pass.as_str(),
        "lettertextmarker",
        "displaynamemarker",
        olga_key.as_str(),
        ivan_key.as_str(),
        olga.as_str(),
        ivan.as_str(),
        ivan_library.as_str(),
        olga_device.as_str(),
        ivan_device.as_str(),
    ] {
        assert!(!log.contains(secret), "{secret} logged:\n{log}");
    }
}
