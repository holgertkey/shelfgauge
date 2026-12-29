//! Hubs on loopback ports and libraries that use them, for the hub client tests.
//! Several hubs of one test each have a name of their own ([`TestHub::named`]).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use shelfgauge::annotations::export::Exporter;
use shelfgauge::annotations::store::UserData;
use shelfgauge::config::Config;
use shelfgauge::container::ReadLimits;
use shelfgauge::format::Registry;
use shelfgauge::hub::config::HubConfig;
use shelfgauge::hub::{Hub, HubState};
use shelfgauge::hub_client::keys::{self, AccountKey, PersonalKey};
use shelfgauge::hub_client::store as hub_store;
use shelfgauge::library::Library;
use shelfgauge::profiles::ProfileId;
use shelfgauge::scanner::{BackgroundScan, ScanProgress, Scanner};
use shelfgauge::storage::{open_read_pool, open_writer};
use shelfgauge::web::{self, AppState};
use tower::ServiceExt;

pub const HOST: &str = "127.0.0.1:8742";
pub const ORIGIN: &str = "http://127.0.0.1:8742";

/// Scans `library` (one thread, the built-in formats).
fn scan(library: &Library) {
    let mut conn = open_writer(&library.db_path()).unwrap();
    Scanner {
        library,
        exclude: &[],
        registry: &Registry::with_builtin_formats(),
        reread: false,
        limits: ReadLimits::default(),
        threads: 1,
        progress: &ScanProgress::default(),
        cancel: &AtomicBool::new(false),
    }
    .run(&mut conn)
    .unwrap();
}

/// A hub served on a loopback port (invite-only, as by default).
pub struct TestHub {
    pub _dir: tempfile::TempDir,
    pub state: HubState,
    /// The same hub for direct API calls (what a phone would do).
    pub app: Router,
    pub url: String,
    /// The hub's name: the `Host` of the direct API calls (`127.0.0.1:<port>`, or the
    /// name of [`TestHub::named`]).
    pub name: String,
    /// Stops the server ([`TestHub::stop`]).
    pub stop: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl TestHub {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// A hub with `edit` applied to its config.
    pub async fn start_with(edit: impl FnOnce(&mut HubConfig)) -> Self {
        Self::start_on(Self::listener(), edit).await
    }

    /// A free loopback port, taken before the hub starts: hubs that name each other.
    pub fn listener() -> std::net::TcpListener {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap()
    }

    /// [`TestHub::start_with`] on `listener`.
    pub async fn start_on(
        listener: std::net::TcpListener,
        edit: impl FnOnce(&mut HubConfig),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = HubConfig::default();
        edit(&mut config);
        config.server.port = port;
        let state = HubState::new(Hub::with_config(dir.path(), config).unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(shelfgauge::hub::serve(
            listener,
            state.clone(),
            async move {
                let _ = stopped.await;
            },
        ));
        let app = shelfgauge::hub::router(state.clone())
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        Self {
            _dir: dir,
            state,
            app,
            url: format!("http://127.0.0.1:{port}"),
            name: format!("127.0.0.1:{port}"),
            stop: std::sync::Mutex::new(Some(stop)),
        }
    }

    /// A hub with the DNS name `name` (`one.example`), as behind its own reverse proxy:
    /// one of several hubs in a test. No DNS is asked: `url` stays plain HTTP on
    /// loopback, and the name goes in the `Host` header.
    pub async fn named(name: &str) -> Self {
        let mut hub =
            Self::start_with(|config| config.server.allowed_hosts = vec![name.to_owned()]).await;
        hub.name = name.to_owned();
        hub
    }

    /// Stops serving: the libraries find the hub unreachable.
    pub async fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
        // Until the port refuses connections.
        let address = self.url.trim_start_matches("http://").to_owned();
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(&address).await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the hub did not stop");
    }

    pub fn invite(&self) -> String {
        let (invite, _) = self
            .state
            .hub()
            .invite(shelfgauge::annotations::now())
            .unwrap();
        invite.as_str().to_owned()
    }

    /// A direct API call: status and JSON body.
    pub async fn api(
        &self,
        method: Method,
        route: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/{route}"))
            .header(header::HOST, &self.name);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A blob as a device fetches it: status and body.
    pub async fn blob(&self, token: &str, id: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("/api/pub/{id}/{path}"))
            .header(header::HOST, &self.name)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// A catalog blob as a device (or the library) fetches it: status and body.
    pub async fn catalog_blob(&self, token: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("/api/catalog/{path}"))
            .header(header::HOST, &self.name)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// A blob of a library's audience catalog as a person of another library fetches
    /// it with the read token `read_token` (V3 Phase 51): status and body.
    #[allow(dead_code)]
    pub async fn audience_blob(&self, read_token: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("/api/audience/{path}"))
            .header(header::HOST, &self.name)
            .header(header::AUTHORIZATION, format!("Bearer {read_token}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// `GET /api/lent/{id}/{path}` with a read token (V3 Phase 52): a blob of a copy
    /// a library shares.
    pub async fn lent_blob(&self, read_token: &str, id: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(format!("/api/lent/{id}/{path}"))
            .header(header::HOST, &self.name)
            .header(header::AUTHORIZATION, format!("Bearer {read_token}"))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    /// All records of the account: `(kind, id, data)`, newest state per record.
    pub async fn records(&self, token: &str) -> Vec<(String, String, Option<Vec<u8>>)> {
        use base64::Engine as _;
        let (status, body) = self
            .api(Method::GET, "sync?since=0", Some(token), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["kind"].as_str().unwrap().to_owned(),
                    r["id"].as_str().unwrap().to_owned(),
                    r["data"].as_str().map(|d| {
                        base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(d)
                            .unwrap()
                    }),
                )
            })
            .collect()
    }

    pub fn device_count(&self) -> usize {
        self.state.hub().libraries().unwrap()[0].usage.devices as usize
    }
}

/// A scanned library whose `[hub] url` points at `hub_url`.
pub struct Lib {
    pub _dir: tempfile::TempDir,
    pub library: Library,
    pub userdata: Arc<UserData>,
    pub router: Router,
    pub state: AppState,
    pub scan: Arc<BackgroundScan>,
    /// The session token sent with requests ([`Lib::act_as`]).
    pub session: std::sync::Mutex<Option<String>>,
}

impl Drop for Lib {
    fn drop(&mut self) {
        self.scan.shutdown();
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// The body as text (lossy for a binary body; see `bytes`).
    pub body: String,
    pub bytes: Vec<u8>,
}

impl Reply {
    pub fn location(&self) -> &str {
        self.headers[header::LOCATION].to_str().unwrap()
    }
}

impl Lib {
    pub fn new(hub_url: &str, name: &str) -> Self {
        Self::with_books(
            hub_url,
            name,
            &[
                ("book.txt", super::txt_gutenberg().into_bytes()),
                ("locked.epub", super::epub3_drm()),
            ],
        )
    }

    /// A library with these files.
    pub fn with_books(hub_url: &str, name: &str, files: &[(&str, Vec<u8>)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        for (file, data) in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        scan(&library);
        let userdata = Arc::new(UserData::open(&library.userdata_path()).unwrap());
        let exporter = Exporter::new(library.annotations_dir(), "http://127.0.0.1:8742/");
        let mut config = Config::default();
        config.hub.url = hub_url.to_owned();
        config.hub.instance_name = name.to_owned();
        config.validate().unwrap();
        let pool = open_read_pool(&library.db_path(), 2).unwrap();
        let scan = Arc::new(BackgroundScan::new(library.clone(), Vec::new()));
        let state = AppState::new(library.clone(), &config, pool, Arc::clone(&scan))
            .with_annotations(Arc::clone(&userdata), exporter);
        Self {
            _dir: dir,
            library: library.clone(),
            userdata,
            router: super::local(web::router(state.clone())),
            state,
            scan,
            session: std::sync::Mutex::new(None),
        }
    }

    /// The same library after a restart of the program: nothing kept in memory.
    pub fn restart(&mut self) {
        let exporter = Exporter::new(self.library.annotations_dir(), "http://127.0.0.1:8742/");
        let pool = open_read_pool(&self.library.db_path(), 2).unwrap();
        let config = self.state.config();
        self.state = AppState::new(self.library.clone(), &config, pool, Arc::clone(&self.scan))
            .with_annotations(Arc::clone(&self.userdata), exporter);
        self.router = super::local(web::router(self.state.clone()));
    }

    /// Scans the library folder again (after files were added, moved or removed).
    pub fn rescan(&self) {
        scan(&self.library);
    }

    /// The library's folder.
    pub fn root(&self) -> &std::path::Path {
        self._dir.path()
    }

    pub async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            bytes: bytes.to_vec(),
        }
    }

    /// Sends the next requests with this session token (`None`: without one).
    pub fn act_as(&self, token: Option<&str>) {
        *self.session.lock().unwrap() = token.map(str::to_owned);
    }

    fn with_session(
        &self,
        mut request: axum::http::request::Builder,
    ) -> axum::http::request::Builder {
        if let Some(token) = &*self.session.lock().unwrap() {
            request = request.header(header::COOKIE, format!("shelfgauge-profile={token}"));
        }
        request
    }

    pub async fn get(&self, uri: &str) -> Reply {
        self.send(
            self.with_session(Request::get(uri).header(header::HOST, HOST))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    pub async fn post(&self, uri: &str, form: &[(&str, &str)]) -> Reply {
        let body = form
            .iter()
            .map(|(k, v)| format!("{k}={}", urlencode(v)))
            .collect::<Vec<_>>()
            .join("&");
        self.send(
            self.with_session(
                Request::post(uri)
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
            )
            .body(Body::from(body))
            .unwrap(),
        )
        .await
    }

    /// Posts JSON (an annotation, a position).
    pub async fn json(&self, uri: &str, body: serde_json::Value) -> Reply {
        self.send(
            self.with_session(
                Request::post(uri)
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::CONTENT_TYPE, "application/json"),
            )
            .body(Body::from(body.to_string()))
            .unwrap(),
        )
        .await
    }

    /// The id of the book whose file name is `file`.
    pub fn book(&self, file: &str) -> i64 {
        let conn = open_writer(&self.library.db_path()).unwrap();
        conn.query_row(
            "SELECT b.id FROM books b JOIN containers c ON c.id = b.container_id
              WHERE c.path = ?1",
            [file],
            |row| row.get(0),
        )
        .unwrap_or_else(|e| panic!("no book {file}: {e}"))
    }

    pub fn account(&self) -> Option<hub_store::HubAccount> {
        self.account_of(ProfileId::FIRST)
    }

    /// The library on its hub.
    pub fn hub_library(&self) -> hub_store::HubLibrary {
        hub_store::library(&self.userdata.lock()).unwrap().unwrap()
    }

    pub fn account_of(&self, profile: ProfileId) -> Option<hub_store::HubAccount> {
        hub_store::account(&self.userdata.lock(), profile).unwrap()
    }

    /// A library put on `hub` (handle `home`; its first admin `admin`, with this
    /// computer as their device).
    pub async fn registered(hub: &TestHub) -> Self {
        let lib = Self::new(&hub.url, "Home library");
        lib.create_library(&hub.invite()).await;
        lib
    }

    /// Puts the library on its hub with the hub invite code `invite`.
    pub async fn create_library(&self, invite: &str) {
        let reply = self
            .post(
                "/settings/hub",
                &[
                    ("action", "create"),
                    ("handle", "home"),
                    ("owner_name", "admin"),
                    ("here", "on"),
                    ("invite", invite),
                ],
            )
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(reply.location(), "/settings/hub?done=registering");
        self.registration_done().await;
        assert!(
            hub_store::library(&self.userdata.lock()).unwrap().is_some(),
            "{}",
            self.get("/settings/hub").await.body
        );
    }

    /// Waits until the registration in the background is over (the hub page no
    /// longer refreshes itself), at most 30 s.
    pub async fn registration_done(&self) {
        for _ in 0..300 {
            let page = self.get("/settings/hub").await;
            if !page.body.contains("http-equiv=\"refresh\"") {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the registration did not end");
    }

    /// Pairs the first admin's phone: its device token and the keys of the pairing's payload
    /// (opened with the one-time key of the link's fragment).
    pub async fn phone(&self, hub: &TestHub) -> Phone {
        let reply = self.post("/profile/devices", &[("action", "pair")]).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let (secret, one_time) = pairing_link(&reply.body, &hub.url);
        pair_with(hub, &secret, &one_time).await
    }

    /// Invites profile `id` (`invite`) or resets its password (`reset`): the link's
    /// secret and one-time key.
    pub async fn invite_link(&self, hub: &TestHub, id: i64, action: &str) -> (String, AccountKey) {
        let reply = self
            .post(&format!("/settings/profiles/{id}/{action}"), &[])
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
        let prefix = format!("{}/invite#", hub.url);
        let start = reply.body.find(&prefix).expect("the page shows the link") + prefix.len();
        let fragment: String = reply.body[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let (secret, key) = fragment.split_once('.').unwrap();
        let key = AccountKey::new(
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        (secret.to_owned(), key)
    }

    /// **Invite someone** without a name: the new profile's id and name, and the invite
    /// link's secret and one-time key.
    pub async fn invite_unnamed(&self, hub: &TestHub) -> (i64, String, String, AccountKey) {
        let reply = self
            .post("/settings/profiles", &[("name", ""), ("hub_invite", "1")])
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        // Done leads back to Settings → Profiles.
        assert!(
            reply.body.contains("href=\"/settings/profiles\">Done"),
            "{}",
            reply.body
        );
        let prefix = format!("{}/invite#", hub.url);
        let start = reply.body.find(&prefix).expect("the page shows the link") + prefix.len();
        let fragment: String = reply.body[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let (secret, key) = fragment.split_once('.').unwrap();
        let id: i64 = self.value("SELECT max(id) FROM profiles");
        let name: String = self.value(&format!("SELECT name FROM profiles WHERE id = {id}"));
        let key = AccountKey::new(
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        (id, name, secret.to_owned(), key)
    }

    /// Adds a profile `name` made for the hub (**Invite someone**): its id and the
    /// invite link's secret and one-time key.
    pub async fn invite_someone(&self, hub: &TestHub, name: &str) -> (i64, String, AccountKey) {
        let reply = self
            .post("/settings/profiles", &[("name", name), ("hub_invite", "1")])
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        // Done leads back to Settings → Profiles.
        assert!(
            reply.body.contains("href=\"/settings/profiles\">Done"),
            "{}",
            reply.body
        );
        let prefix = format!("{}/invite#", hub.url);
        let start = reply.body.find(&prefix).expect("the page shows the link") + prefix.len();
        let fragment: String = reply.body[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let (secret, key) = fragment.split_once('.').unwrap();
        let id: i64 = self.value(&format!(
            "SELECT id FROM profiles WHERE name = '{}'",
            name.replace('\'', "''")
        ));
        let key = AccountKey::new(
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        (id, secret.to_owned(), key)
    }

    /// Syncs now (push, pull, merge).
    pub async fn sync(&self) {
        let reply = self.post("/profile/devices", &[("action", "sync")]).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(reply.location(), "/profile/devices?done=synced");
    }

    /// Creates a bookmark at `block` of book `id`; its id.
    pub async fn bookmark(&self, id: i64, block: &str) -> String {
        let reply = self
            .json(
                &format!("/book/{id}/annotations"),
                serde_json::json!({ "block": block }),
            )
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        let value: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
        value["id"].as_str().unwrap().to_owned()
    }

    /// Runs `sql` on the user-data database.
    pub fn sql(&self, sql: &str) {
        self.userdata.lock().execute_batch(sql).unwrap();
    }

    /// One value of a query on the user-data database.
    pub fn value<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.userdata
            .lock()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    /// The owner's shelf.
    pub fn shelf(&self) -> Vec<hub_store::ShelfEntry> {
        hub_store::shelf(&self.userdata.lock(), ProfileId::FIRST).unwrap()
    }

    /// Changes of the owner waiting to be pushed.
    pub fn outbox(&self) -> i64 {
        hub_store::outbox_len(&self.userdata.lock(), ProfileId::FIRST).unwrap()
    }

    /// Publishes book `id` ("Open on phone"); the `hub` code of the outcome.
    pub async fn publish(&self, id: i64) -> String {
        self.shelf_action(id, "publish").await
    }

    /// Downloads the book file of book `id` ("Download book file").
    pub async fn export(&self, id: i64) -> Reply {
        let reply = self
            .post(&format!("/book/{id}/hub"), &[("action", "export")])
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        reply
    }

    pub async fn shelf_action(&self, id: i64, action: &str) -> String {
        let reply = self
            .post(&format!("/book/{id}/hub"), &[("action", action)])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let location = reply.location().to_owned();
        let prefix = format!("/book/{id}?hub=");
        assert!(location.starts_with(&prefix), "{location}");
        location[prefix.len()..]
            .trim_end_matches("#shelf")
            .to_owned()
    }
}

/// Redeems pairing `secret` and opens its payload with `one_time` (base64url), as the
/// hub reader's `/pair` page does.
pub async fn pair_with(hub: &TestHub, secret: &str, one_time: &str) -> Phone {
    use base64::Engine as _;
    let (status, body) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": secret })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let one_time = AccountKey::new(b64.decode(one_time).unwrap().try_into().unwrap());
    let payload = b64.decode(body["payload"].as_str().unwrap()).unwrap();
    let slots =
        keys::open_slots(&one_time, keys::PAIRING_KIND, &payload).expect("the payload opens");
    Phone {
        token: body["token"].as_str().unwrap().to_owned(),
        device: body["device"].as_i64().unwrap(),
        key: AccountKey::new(*slots.account()),
        personal: slots.newest_personal().map(|(key_id, key)| PersonalKey {
            key_id,
            key: AccountKey::new(*key),
        }),
    }
}

/// The record kinds a device seals under the personal key (inside kind `p`).
pub const PERSONAL_KINDS: [&str; 4] = ["annotation", "pin", "position", "shelf_item"];

/// A device as the hub reader holds it: its token and the account's keys.
pub struct Phone {
    pub token: String,
    pub device: i64,
    pub key: AccountKey,
    pub personal: Option<PersonalKey>,
}

impl Phone {
    /// Every record of the account as the device reads it: `(kind, id, plaintext)`,
    /// a personal record under its inner kind and id (`None` for a deletion).
    pub async fn pull(&self, hub: &TestHub) -> Vec<(String, String, Option<serde_json::Value>)> {
        device_records(hub, &self.token, &self.key, self.personal.as_ref()).await
    }

    /// Pushes one record (`None` deletes it): an annotation, position or own shelf
    /// entry under the personal key, any other kind under the account key.
    pub async fn push(
        &self,
        hub: &TestHub,
        kind: &str,
        id: &str,
        plain: Option<serde_json::Value>,
    ) {
        match &self.personal {
            Some(personal) if PERSONAL_KINDS.contains(&kind) => {
                push_personal(hub, &self.token, personal, kind, id, plain).await;
            }
            _ => push_record(hub, &self.token, &self.key, kind, id, plain).await,
        }
    }

    /// Takes the delivered book with `content` off the shelf, as the reader does.
    pub async fn release(&self, hub: &TestHub, content: &[u8]) {
        release(hub, &self.token, &self.key, content).await;
    }

    /// The plaintext of record `id` of `kind`.
    pub async fn record(&self, hub: &TestHub, kind: &str, id: &str) -> serde_json::Value {
        self.pull(hub)
            .await
            .into_iter()
            .find(|(k, i, _)| k == kind && i == id)
            .and_then(|(_, _, plain)| plain)
            .unwrap_or_else(|| panic!("no {kind} {id}"))
    }
}

/// Every record of a device's account under the account key, opened with `key`
/// (personal records left out).
pub async fn pull_records(
    hub: &TestHub,
    token: &str,
    key: &AccountKey,
) -> Vec<(String, String, Option<serde_json::Value>)> {
    device_records(hub, token, key, None).await
}

/// Every record of a device's account: under the account key opened with `key`, the
/// personal ones with `personal` under their inner kind and id (left out without it;
/// a deleted one under its hub id with kind `p`).
pub async fn device_records(
    hub: &TestHub,
    token: &str,
    key: &AccountKey,
    personal: Option<&PersonalKey>,
) -> Vec<(String, String, Option<serde_json::Value>)> {
    let json = |bytes: &[u8]| serde_json::from_slice(bytes).unwrap();
    hub.records(token)
        .await
        .into_iter()
        .filter_map(|(kind, id, data)| match (kind.as_str(), personal, data) {
            (keys::PERSONAL_KIND, None, _) => None,
            (keys::PERSONAL_KIND, Some(personal), Some(d)) => {
                let inner = personal.open(&id, &d).unwrap();
                Some((inner.kind, inner.id, Some(json(&inner.plain))))
            }
            (keys::PERSONAL_KIND, Some(_), None) => Some((kind, id, None)),
            (_, _, data) => {
                let plain = data.map(|d| json(&keys::open_record(key, &kind, &id, &d).unwrap()));
                Some((kind, id, plain))
            }
        })
        .collect()
}

/// Pushes one personal record of `kind` with inner id `id` (`None` deletes it).
pub async fn push_personal(
    hub: &TestHub,
    token: &str,
    personal: &PersonalKey,
    kind: &str,
    id: &str,
    plain: Option<serde_json::Value>,
) {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (hub_id, data) = match plain {
        Some(p) => {
            let (hub_id, sealed) = personal
                .seal(kind, id, &serde_json::to_vec(&p).unwrap())
                .unwrap();
            (hub_id, Some(b64.encode(sealed)))
        }
        None => (personal.record_id(kind, id), None),
    };
    let (status, body) = hub
        .api(
            Method::POST,
            "sync",
            Some(token),
            Some(serde_json::json!({ "records": [{ "kind": "p", "id": hub_id, "data": data }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Takes the delivered book with `content` off a device's shelf: its `shelf_release`.
pub async fn release(hub: &TestHub, token: &str, key: &AccountKey, content: &[u8]) {
    use base64::Engine as _;
    let content_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(content);
    push_record(
        hub,
        token,
        key,
        keys::SHELF_RELEASE_KIND,
        &keys::shelf_id(key, content),
        Some(serde_json::json!({
            "content_key": content_key,
            "released_at": shelfgauge::annotations::now(),
        })),
    )
    .await;
}

/// Pushes one record of a device's account sealed with `key` (`None` deletes it).
pub async fn push_record(
    hub: &TestHub,
    token: &str,
    key: &AccountKey,
    kind: &str,
    id: &str,
    plain: Option<serde_json::Value>,
) {
    use base64::Engine as _;
    let data = plain.map(|p| {
        let sealed = shelfgauge::hub_client::keys::seal_record(
            key,
            kind,
            id,
            &serde_json::to_vec(&p).unwrap(),
        )
        .unwrap();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed)
    });
    let (status, body) = hub
        .api(
            Method::POST,
            "sync",
            Some(token),
            Some(serde_json::json!({ "records": [{ "kind": kind, "id": id, "data": data }] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A password body as the hub reader sends it (login key, salt and bundle derived
/// from `byte`; the bundle seals `account_key` under a wrapping key of `byte`s).
pub fn password_body(byte: u8, account_key: &AccountKey) -> serde_json::Value {
    use base64::Engine as _;
    let b64 = |d: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(d);
    let bundle = keys::seal_slots(
        &AccountKey::new([byte; 32]),
        keys::BUNDLE_KIND,
        &keys::slots(account_key, None),
    )
    .unwrap();
    serde_json::json!({
        "login_key": b64(&[byte; 32]),
        "salt": b64(&[byte; 16]),
        "kdf": { "memory_kib": 19456, "iterations": 2 },
        "bundle": b64(&bundle),
    })
}

/// What a member's device has after redeeming an invite: its token, the payload and
/// the personal key it made (generation 1).
pub struct Member {
    pub token: String,
    pub account: String,
    pub payload: shelfgauge::hub_client::keys::InvitePayload,
    pub personal: PersonalKey,
}

impl TestHub {
    /// Redeems an invite as the person's browser does: preview, open the payload with
    /// the one-time key, choose `name` and a password.
    pub async fn redeem(&self, secret: &str, one_time: &AccountKey, name: &str) -> Member {
        use base64::Engine as _;
        let (status, preview) = self
            .api(
                Method::POST,
                "invites/preview",
                None,
                Some(serde_json::json!({ "secret": secret })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(preview["payload"].as_str().unwrap())
            .unwrap();
        let payload = shelfgauge::hub_client::keys::open_invite(one_time, &sealed).unwrap();
        let account_key = AccountKey::new(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&payload.account_key)
                .unwrap()
                .try_into()
                .unwrap(),
        );
        let (status, body) = self
            .api(
                Method::POST,
                "invites/redeem",
                None,
                Some(serde_json::json!({
                    "secret": secret,
                    "name": name,
                    "password": password_body(1, &account_key),
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        Member {
            token: body["token"].as_str().unwrap().to_owned(),
            account: body["account"].as_str().unwrap().to_owned(),
            payload,
            personal: PersonalKey::generate().unwrap(),
        }
    }
}

pub fn urlencode(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// The pairing link on its page: `(secret, one-time key text)`.
pub fn pairing_link(body: &str, hub_url: &str) -> (String, String) {
    let prefix = format!("{hub_url}/pair#");
    let start = body.find(&prefix).expect("the page shows the link") + prefix.len();
    let fragment: String = body[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let (secret, key) = fragment.split_once('.').unwrap();
    (secret.to_owned(), key.to_owned())
}

/// An outsider of the library `handle` (its owner `name`, with a paired device): the
/// device's token and the account's public id.
pub async fn outsider(
    hub: &TestHub,
    handle: &str,
    name: &str,
) -> (String, shelfgauge::hub::AccountId) {
    let (status, created) = hub
        .api(
            Method::POST,
            "libraries",
            None,
            Some(serde_json::json!({
                "handle": handle, "owner_name": name, "invite": hub.invite(),
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let owner = created["token"].as_str().unwrap().to_owned();
    let (_, pairing) = hub
        .api(
            Method::POST,
            "pairings",
            Some(&owner),
            Some(serde_json::json!({ "payload": "c2xvdHM" })),
        )
        .await;
    let (status, paired) = hub
        .api(
            Method::POST,
            "pair",
            None,
            Some(serde_json::json!({ "secret": pairing["secret"] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{paired}");
    (
        paired["token"].as_str().unwrap().to_owned(),
        paired["account"].as_str().unwrap().parse().unwrap(),
    )
}

/// A small FB2 book.
pub fn fb2_book(title: &str, author: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<FictionBook><description><title-info><genre>sf</genre><author><first-name>{author}</first-name><last-name>Writer</last-name></author>
<book-title>{title}</book-title><annotation><p>About {title}.</p></annotation></title-info></description><body><section><p>Text of {title}.</p></section></body></FictionBook>"#
    )
    .into_bytes()
}

/// A library on the hub with books in folders:
///
/// ```text
/// sf/alpha.fb2          Alpha
/// sf/inner/beta.fb2     Beta
/// closed/gamma.fb2      Gamma
/// closed/alpha.fb2      Alpha (the same bytes as sf/alpha.fb2)
/// ```
pub async fn showcase_library(hub: &TestHub) -> Lib {
    let lib = Lib::with_books(
        &hub.url,
        "Home library",
        &[
            ("sf/alpha.fb2", fb2_book("Alpha", "Anna")),
            ("sf/inner/beta.fb2", fb2_book("Beta", "Boris")),
            ("closed/gamma.fb2", fb2_book("Gamma", "Gleb")),
            ("closed/alpha.fb2", fb2_book("Alpha", "Anna")),
        ],
    );
    lib.create_library(&hub.invite()).await;
    lib
}

pub async fn open_folder(lib: &Lib, path: &str, open: bool) {
    let mut form = vec![("path", path)];
    if open {
        form.push(("open", "1"));
    }
    let reply = lib.post("/showcase", &form).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
}

/// The audience catalog as a person granted access reads it with the read token and
/// the audience key generations they hold: the index's header, the index and the
/// entries by title.
pub async fn read_audience(
    hub: &TestHub,
    library: &shelfgauge::hub::AccountId,
    read_token: &str,
    keys: &[shelfgauge_core::access::AudienceKey],
) -> (
    shelfgauge_core::catalog::CatalogHeader,
    shelfgauge_core::catalog::Index,
    Vec<shelfgauge_core::catalog::Entry>,
) {
    use shelfgauge::hub_client::catalog::{open, open_catalog_key};
    use shelfgauge::hub_client::keys::AccountKey;
    use shelfgauge_core::catalog::{
        AUDIENCE_SCOPE, CatalogHeader, CatalogPath, Chunk, Index, MAX_CHUNK_LEN, MAX_INDEX_LEN,
        ScopedPath, parse_envelope,
    };
    let (status, blob) = hub.audience_blob(read_token, "index").await;
    assert_eq!(status, StatusCode::OK);
    let header = CatalogHeader::decode(parse_envelope(&blob).unwrap().header).unwrap();
    assert_eq!(header.key_scope, AUDIENCE_SCOPE);
    assert_eq!(header.library, library.to_string());
    let audience = keys
        .iter()
        .find(|k| k.key_id == header.key_id)
        .expect("the generation the index names");
    let key = open_catalog_key(&header, &AccountKey::new(audience.bytes().unwrap())).unwrap();
    let index_path = ScopedPath::audience(CatalogPath::Index);
    let index =
        Index::decode(&open(library, &key, index_path, &blob, MAX_INDEX_LEN).unwrap()).unwrap();
    let mut entries = Vec::new();
    for info in &index.chunks {
        let path = CatalogPath::Chunk(info.number);
        let (status, sealed) = hub.audience_blob(read_token, &path.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        let plain = open(
            library,
            &key,
            ScopedPath::audience(path),
            &sealed,
            MAX_CHUNK_LEN,
        )
        .unwrap();
        index.check_chunk(info.number, &plain).unwrap();
        entries.extend(Chunk::decode(&plain).unwrap().entries);
    }
    entries.sort_by(|a, b| a.title.cmp(&b.title));
    (header, index, entries)
}
