//! The web server: an axum app over the read pool, with embedded assets.
//!
//! Startup is split so the binary can fail fast: [`bind`] checks the bind safety rule
//! and takes the fixed port (a busy port is an error, never a fallback), [`router`]
//! builds the app, and [`serve`] runs it until a shutdown signal.
//!
//! Routes come in four groups: *public* (assets), *read* (browsing), *admin* (rescan,
//! the Dashboard, settings)
//! and *user writes* (annotations, reading position); all but public pass through the
//! authentication slot
//! ([`security::Auth`]). The picker and the login pages sit outside it: they are where
//! a profile is chosen or logged into, and handle requests from other devices
//! themselves. Every request goes through the `Host` check, the reach classification
//! (this computer or another device) and, for state-changing methods, the `Origin`
//! check (see [`security`]). All paths are registered and generated through [`Urls`],
//! which applies `server.base_path`.

use std::collections::VecDeque;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};

use crate::annotations::export::Exporter;
use crate::annotations::store::UserData;
use crate::annotations::text::BookText;
use crate::config::{AnnotationsConfig, Config, ConfigOverrides, LiveConfig, ServerConfig};
use crate::container::ReadLimits;
use crate::format::Registry;
use crate::format::model::BookContent;
use crate::hub::AccountId;
use crate::library::Library;
use crate::logging::in_current_span;
use crate::profiles::password::AddressLimiter;
use crate::profiles::pin::PinLimiter;
use crate::render::load;
use crate::scanner::BackgroundScan;
use crate::storage::ReadPool;
use crate::storage::StorageError;
use crate::storage::books::BookDetails;
use crate::storage::scans::scan_generation;
use crate::storage::stats::{DuplicateSummary, LibraryStats, identical_summary, library_stats};

pub(crate) mod assets;
mod error;
mod hub_state;
pub mod hub_sync;
mod layout;
mod profile;
mod qr;
pub(crate) mod reader_view;
mod routes;
pub mod security;
mod sidebar;
pub(crate) mod trace;
mod urls;

use error::AppError;

pub use security::{Auth, HostAllowlist, Reach};
pub use urls::Urls;

/// Errors that keep the server from starting.
#[derive(Debug, thiserror::Error)]
pub enum WebError {
    /// `bind` is not a loopback address and no authentication is configured.
    #[error(
        "refusing to listen on {0}: it is not a loopback address and `auth` is \"none\". \
         Use 127.0.0.1 or ::1, or for access from other devices set `auth = \"password\"` \
         in the [server] section of .shelfgauge/config.toml and give an admin profile a \
         password (on My profile, or `shelfgauge profiles set-password <name>`)"
    )]
    UnsafeBind(IpAddr),

    /// `auth = "password"`, but no admin profile has a password.
    #[error(
        "`auth = \"password\"` needs an admin profile with a password, or nobody could \
         manage this library from another device. Set one with `shelfgauge profiles \
         set-password <name>`, or start with `auth = \"none\"` and set it on My profile"
    )]
    NoAdminPassword,

    /// The fixed port is taken by another program.
    #[error(
        "port {} on {} is already in use (is shelfgauge already running?). The port is \
         fixed because it is part of the browser origin: stop the other program, or \
         choose another port with `--port <PORT>` or `server.port` in \
         .shelfgauge/config.toml",
        .0.port(),
        .0.ip()
    )]
    PortInUse(SocketAddr),

    /// Listening failed for another reason.
    #[error("cannot listen on {addr}: {error}")]
    Bind {
        /// The address.
        addr: SocketAddr,
        /// The underlying error.
        error: std::io::Error,
    },
}

/// Everything request handlers share.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

struct Inner {
    library: Library,
    urls: Urls,
    hosts: HostAllowlist,
    auth: Auth,
    pool: ReadPool,
    scan: Arc<BackgroundScan>,
    /// The configuration; its `[server]` section may differ from `server` after a save.
    config: LiveConfig,
    /// The `[server]` settings the server was started with.
    server: ServerConfig,
    /// The command-line overrides (shown on the settings page; they only touch
    /// `[server]`, which stays as started).
    overrides: ConfigOverrides,
    /// Held while the settings page checks and writes `config.toml`.
    save: Mutex<()>,
    userdata: Arc<UserData>,
    exporter: Exporter,
    registry: Registry,
    /// Recently read books, newest last.
    recent: Mutex<VecDeque<RecentBook>>,
    /// The library statistics, until the next scan.
    stats: ScanCache<Arc<LibraryStats>>,
    /// The identical copies (for Explore's notice), until the next scan.
    identical: ScanCache<DuplicateSummary>,
    /// Requests that take longer are logged as slow.
    slow_request: Duration,
    /// Wrong PINs per profile and their lockouts.
    pins: PinLimiter,
    /// Wrong passwords per profile and their lockouts.
    passwords: PinLimiter,
    /// Failed logins per directly connected client address.
    addresses: AddressLimiter,
    /// Books being published to the hub: `(profile id, content key)`.
    publishing: PublishingSet,
    /// The library's catalog on the hub may be out of date (the Showcase or a
    /// publication changed); the sync worker rebuilds it at its next tick.
    catalog_dirty: std::sync::atomic::AtomicBool,
    /// The hub names an account the library does not know yet (a member who just
    /// joined): the sync worker reads the account list at its next round, not only
    /// every `sync_interval_minutes`.
    library_refresh: std::sync::atomic::AtomicBool,
    /// Counts the changes of the Showcase and of publications
    /// ([`mark_catalog_dirty`](AppState::mark_catalog_dirty)): part of the key of
    /// the cached catalog build.
    catalog_epoch: std::sync::atomic::AtomicU64,
    /// The last build of the catalog, for the members' requests between two
    /// changes ([`hub_sync`]).
    catalog_cache: Mutex<Option<hub_sync::CachedCatalog>>,
    /// The client of the library's hub, kept so that calls reuse its connections
    /// (a clone shares the pool); replaced when the hub's URL changes.
    hub_client: Mutex<Option<crate::hub_client::HubClient>>,
    /// The library's registration on its hub, while it runs in the background or
    /// until its refusal is shown (V3 Phase 44).
    registering: Mutex<routes::hub_settings::Registering>,
    /// A restore of the library from its recovery code that someone started on the
    /// hub, as the last round saw it (V3 Phase 48.1): every admin page shows it.
    library_recovery: Mutex<Option<crate::hub_client::PendingRecovery>>,
    /// Which secrets the people's hub accounts have, as the hub last told this computer
    /// as their device: the marks of Explore's Next steps (V3 Phase 56.10).
    hub_secrets: Mutex<std::collections::HashMap<AccountId, crate::hub_client::AccountSecrets>>,
    /// The library as its hub last described it, for the Dashboard (V3 Phase 56.2).
    kept_hub: Mutex<hub_state::KeptHub>,
    /// The people waiting for the admin: the number on the Dashboard's tab.
    waiting: std::sync::atomic::AtomicUsize,
    /// A restart asked for on the settings page (the server stops, the program starts
    /// again with the same arguments).
    restart: Arc<Restart>,
}

/// A restart of the program asked for from the browser.
#[derive(Debug, Default)]
pub struct Restart {
    requested: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl Restart {
    /// Whether a restart was asked for.
    pub fn requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Completes when a restart is asked for.
    pub async fn wait(&self) {
        let notified = self.notify.notified();
        if self.requested() {
            return;
        }
        notified.await;
    }

    fn request(&self) {
        self.requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// The books being published, `(profile id, content key)`, with their upload
/// progress.
type PublishingSet = Arc<Mutex<std::collections::HashMap<(i64, Vec<u8>), Arc<UploadProgress>>>>;

/// How far an upload got: blobs sent of all (0 of 0 while the book is sealed).
#[derive(Debug, Default)]
pub(crate) struct UploadProgress {
    done: std::sync::atomic::AtomicU32,
    total: std::sync::atomic::AtomicU32,
}

impl UploadProgress {
    /// Sets the number of blobs to send.
    pub(crate) fn start(&self, total: usize) {
        let total = u32::try_from(total).unwrap_or(u32::MAX);
        self.total
            .store(total, std::sync::atomic::Ordering::Relaxed);
    }

    /// Counts one blob sent.
    pub(crate) fn advance(&self) {
        self.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// `(done, total)`.
    pub(crate) fn get(&self) -> (u32, u32) {
        (
            self.done.load(std::sync::atomic::Ordering::Relaxed),
            self.total.load(std::sync::atomic::Ordering::Relaxed),
        )
    }
}

/// A book being published (see [`AppState::begin_publishing`]); dropping it ends that.
pub(crate) struct Publishing {
    set: PublishingSet,
    key: (i64, Vec<u8>),
    /// Its progress, also seen by [`AppState::upload_progress`].
    pub(crate) progress: Arc<UploadProgress>,
}

impl Drop for Publishing {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// A value derived from the index, kept until a scan is recorded (see
/// [`scan_generation`]): the statistics are too slow to compute for every page.
struct ScanCache<T>(Mutex<Option<(i64, T)>>);

impl<T: Clone> ScanCache<T> {
    fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// The value for scan `generation`, computed with `f` if needed.
    fn get(
        &self,
        generation: i64,
        conn: &rusqlite::Connection,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, StorageError>,
    ) -> Result<T, AppError> {
        if let Some((cached, value)) = &*self.0.lock().unwrap_or_else(|e| e.into_inner())
            && *cached == generation
        {
            return Ok(value.clone());
        }
        // Computed without the lock: two requests may both compute it, once.
        let value = f(conn)?;
        self.set(generation, value.clone());
        Ok(value)
    }

    fn set(&self, generation: i64, value: T) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, value));
    }
}

/// A parsed book kept in memory: `(book id, content key, content, its text)`; the
/// text is built when first asked for (images do not need it).
type RecentBook = (i64, Vec<u8>, Arc<BookContent>, LazyText);

/// A book's text, shared by the requests that need it.
type LazyText = Arc<OnceLock<Arc<BookText>>>;

/// The number of parsed books kept in memory (images and part changes reuse them).
const RECENT_BOOKS: usize = 4;

impl AppState {
    /// Creates the state for `library` with its (validated) `config`.
    ///
    /// Annotations go to an in-memory database until
    /// [`with_annotations`](Self::with_annotations) sets the library's own.
    pub fn new(
        library: Library,
        config: &Config,
        pool: ReadPool,
        scan: Arc<BackgroundScan>,
    ) -> Self {
        let urls = Urls::new(&config.server.base_path);
        let exporter = Exporter::new(
            library.annotations_dir(),
            &display_url(&config.server, &urls),
        );
        Self(Arc::new(Inner {
            library,
            urls,
            config: LiveConfig::new(config.clone()),
            server: config.server.clone(),
            overrides: ConfigOverrides::default(),
            save: Mutex::new(()),
            userdata: Arc::new(
                UserData::open_in_memory().expect("an in-memory database always opens"),
            ),
            exporter,
            hosts: HostAllowlist::new(&config.server),
            auth: Auth::from_config(&config.server),
            pool,
            scan,
            registry: Registry::with_builtin_formats(),
            recent: Mutex::new(VecDeque::new()),
            stats: ScanCache::new(),
            identical: ScanCache::new(),
            slow_request: trace::SLOW_REQUEST,
            pins: PinLimiter::new(),
            passwords: PinLimiter::new(),
            addresses: AddressLimiter::new(),
            publishing: Arc::default(),
            catalog_dirty: std::sync::atomic::AtomicBool::new(true),
            library_refresh: std::sync::atomic::AtomicBool::new(false),
            catalog_epoch: std::sync::atomic::AtomicU64::new(0),
            catalog_cache: Mutex::new(None),
            hub_client: Mutex::new(None),
            registering: Mutex::default(),
            library_recovery: Mutex::new(None),
            hub_secrets: Mutex::default(),
            kept_hub: Mutex::default(),
            waiting: std::sync::atomic::AtomicUsize::new(0),
            restart: Arc::default(),
        }))
    }

    /// Uses `userdata` for annotations and reading positions and `exporter` for their
    /// Markdown export. Call it right after [`new`](Self::new), before the state is
    /// shared.
    ///
    /// # Panics
    ///
    /// If the state has already been cloned.
    pub fn with_annotations(mut self, userdata: Arc<UserData>, exporter: Exporter) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("the state is not shared yet");
        inner.userdata = userdata;
        inner.exporter = exporter;
        if let Err(e) = self.count_waiting(&self.userdata().lock()) {
            tracing::error!(error = %e, "cannot count who waits for an answer");
        }
        self
    }

    /// Shares `config` (the same handle as the background scan's) instead of a copy of
    /// the config given to [`new`](Self::new), and keeps the command-line `overrides`
    /// to apply again after the settings page saves. Call it right after
    /// [`new`](Self::new), before the state is shared; `config` must hold the same
    /// `[server]` settings.
    ///
    /// # Panics
    ///
    /// If the state has already been cloned.
    pub fn with_config(mut self, config: LiveConfig, overrides: ConfigOverrides) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("the state is not shared yet");
        inner.config = config;
        inner.overrides = overrides;
        self
    }

    /// Logs requests that take longer than `threshold` at `info` as slow requests
    /// (default: one second). Call it right after [`new`](Self::new), before the state
    /// is shared.
    ///
    /// # Panics
    ///
    /// If the state has already been cloned.
    pub fn with_slow_request(mut self, threshold: Duration) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("the state is not shared yet");
        inner.slow_request = threshold;
        self
    }

    /// The library being served.
    pub fn library(&self) -> &Library {
        &self.0.library
    }

    /// The URL helper.
    pub fn urls(&self) -> &Urls {
        &self.0.urls
    }

    /// The accepted `Host` values.
    pub fn hosts(&self) -> &HostAllowlist {
        &self.0.hosts
    }

    /// The configured authentication.
    pub fn auth(&self) -> Auth {
        self.0.auth
    }

    /// The read-connection pool (use it on a blocking thread).
    pub fn pool(&self) -> &ReadPool {
        &self.0.pool
    }

    /// The background scan.
    pub fn scan(&self) -> &BackgroundScan {
        &self.0.scan
    }

    /// The current configuration: take it once per request. Its `[server]` section is
    /// always the one the server was started with.
    pub fn config(&self) -> Arc<Config> {
        self.0.config.get()
    }

    /// The shared configuration handle.
    pub fn live_config(&self) -> &LiveConfig {
        &self.0.config
    }

    /// The `[server]` settings the server runs with (fixed at startup).
    pub fn server(&self) -> &ServerConfig {
        &self.0.server
    }

    /// The command-line overrides of the config file.
    pub fn overrides(&self) -> &ConfigOverrides {
        &self.0.overrides
    }

    /// Entries per list page (`library.page_size`).
    pub fn page_size(&self) -> u32 {
        self.config().library.page_size
    }

    /// The user-data database.
    pub fn userdata(&self) -> &UserData {
        &self.0.userdata
    }

    /// The client of the hub at `url`: the kept one (sharing its connections) while
    /// the URL stays the same, else a new one kept from now on.
    pub(crate) fn hub_client(
        &self,
        url: &crate::hub_client::HubUrl,
    ) -> crate::hub_client::HubClient {
        let mut kept = self.0.hub_client.lock().unwrap_or_else(|e| e.into_inner());
        match &*kept {
            Some(client) if client.url() == url => client.clone(),
            _ => {
                let client = crate::hub_client::HubClient::new(url.clone());
                *kept = Some(client.clone());
                client
            }
        }
    }

    /// Asks the sync worker to rebuild the hub's catalog at its next tick, and moves
    /// the catalog epoch on (a cached build is not used again).
    pub(crate) fn mark_catalog_dirty(&self) {
        self.0
            .catalog_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0
            .catalog_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The catalog epoch (see [`mark_catalog_dirty`](Self::mark_catalog_dirty)).
    pub(crate) fn catalog_epoch(&self) -> u64 {
        self.0
            .catalog_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A restore of the library from its recovery code that waits on the hub, as the
    /// last round saw it.
    pub(crate) fn library_recovery(&self) -> Option<crate::hub_client::PendingRecovery> {
        *self
            .0
            .library_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Notes what the last round saw of a restore of the library.
    pub(crate) fn set_library_recovery(&self, pending: Option<crate::hub_client::PendingRecovery>) {
        let mut kept = (self.0.library_recovery.lock()).unwrap_or_else(|e| e.into_inner());
        if pending.is_some() && *kept != pending {
            tracing::warn!(
                "someone started to restore this library on its hub from its recovery code; \
                 cancel it on Settings, Hub unless it is you"
            );
        }
        *kept = pending;
    }

    /// Which secrets the hub account `account` has, as far as is known here.
    pub(crate) fn hub_secrets(&self, account: AccountId) -> crate::hub_client::AccountSecrets {
        let kept = (self.0.hub_secrets.lock()).unwrap_or_else(|e| e.into_inner());
        kept.get(&account).copied().unwrap_or_default()
    }

    /// Changes what is known of the secrets of the hub account `account`.
    pub(crate) fn note_hub_secrets(
        &self,
        account: Option<AccountId>,
        change: impl FnOnce(&mut crate::hub_client::AccountSecrets),
    ) {
        let Some(account) = account else { return };
        let mut kept = (self.0.hub_secrets.lock()).unwrap_or_else(|e| e.into_inner());
        change(kept.entry(account).or_default());
    }

    /// The library's registration on its hub.
    pub(crate) fn registering(
        &self,
    ) -> std::sync::MutexGuard<'_, routes::hub_settings::Registering> {
        self.0.registering.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The cached catalog build.
    pub(crate) fn catalog_cache(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<hub_sync::CachedCatalog>> {
        self.0
            .catalog_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the sync worker to read the library's account list at its next round.
    pub(crate) fn ask_library_refresh(&self) {
        self.0
            .library_refresh
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether the account list was asked for since the last call.
    pub(crate) fn take_library_refresh(&self) -> bool {
        self.0
            .library_refresh
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the catalog was marked out of date since the last call.
    pub(crate) fn take_catalog_dirty(&self) -> bool {
        self.0
            .catalog_dirty
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    /// Marks a book of `profile` as being published; `None` if it already is (a
    /// second click must not start a second upload).
    pub(crate) fn begin_publishing(
        &self,
        profile: crate::profiles::ProfileId,
        content_key: &[u8],
    ) -> Option<Publishing> {
        let key = (profile.0, content_key.to_vec());
        let mut set = self.0.publishing.lock().unwrap_or_else(|e| e.into_inner());
        if set.contains_key(&key) {
            return None;
        }
        let progress = Arc::new(UploadProgress::default());
        set.insert(key.clone(), Arc::clone(&progress));
        Some(Publishing {
            set: Arc::clone(&self.0.publishing),
            key,
            progress,
        })
    }

    /// Whether `profile`'s book `content_key` is being published right now (by any
    /// task of this library).
    pub(crate) fn is_publishing(
        &self,
        profile: crate::profiles::ProfileId,
        content_key: &[u8],
    ) -> bool {
        let set = self.0.publishing.lock().unwrap_or_else(|e| e.into_inner());
        set.contains_key(&(profile.0, content_key.to_vec()))
    }

    /// Holds `profile`'s book `content_key` as being published until the guard is
    /// dropped, as an upload in another task does. For tests.
    #[doc(hidden)]
    pub fn hold_publishing(
        &self,
        profile: crate::profiles::ProfileId,
        content_key: &[u8],
    ) -> Option<impl Drop + use<>> {
        self.begin_publishing(profile, content_key)
    }

    /// The restart handle: [`Restart::wait`] ends the server for a restart.
    pub fn restart(&self) -> Arc<Restart> {
        Arc::clone(&self.0.restart)
    }

    /// Asks for a restart (the settings page, on this computer).
    pub(crate) fn request_restart(&self) {
        self.0.restart.request();
    }

    /// The progress of the book being published, `(done, total)` blobs; `None` when
    /// it is not being published.
    pub(crate) fn upload_progress(
        &self,
        profile: crate::profiles::ProfileId,
        content_key: &[u8],
    ) -> Option<(u32, u32)> {
        let set = self.0.publishing.lock().unwrap_or_else(|e| e.into_inner());
        set.get(&(profile.0, content_key.to_vec()))
            .map(|progress| progress.get())
    }

    /// The user-data database, shared (for work on another thread).
    pub(crate) fn userdata_handle(&self) -> Arc<UserData> {
        Arc::clone(&self.0.userdata)
    }

    /// The annotation export.
    pub fn exporter(&self) -> &Exporter {
        &self.0.exporter
    }

    /// The lockout of wrong profile PINs; its [`hashing`](PinLimiter::hashing) lock
    /// serializes every argon2 run, of PINs and passwords.
    pub(crate) fn pins(&self) -> &PinLimiter {
        &self.0.pins
    }

    /// The lockout of wrong profile passwords.
    pub(crate) fn passwords(&self) -> &PinLimiter {
        &self.0.passwords
    }

    /// The budget of failed logins per client address.
    pub(crate) fn addresses(&self) -> &AddressLimiter {
        &self.0.addresses
    }

    /// The content of `book`, from memory, the content cache or the book file.
    ///
    /// Parses and decodes recursively: call it on a thread with the parser stack.
    pub(crate) fn content(&self, book: &BookDetails) -> Result<Arc<BookContent>, AppError> {
        self.loaded(book).map(|(content, _)| content)
    }

    /// The content of `book` and its rendered text, kept in memory with the content.
    ///
    /// Parses and decodes recursively: call it on a thread with the parser stack.
    pub(crate) fn book_text(
        &self,
        book: &BookDetails,
    ) -> Result<(Arc<BookContent>, Arc<BookText>), AppError> {
        let (content, text) = self.loaded(book)?;
        let text = Arc::clone(text.get_or_init(|| Arc::new(BookText::new(&content))));
        Ok((content, text))
    }

    fn loaded(&self, book: &BookDetails) -> Result<(Arc<BookContent>, LazyText), AppError> {
        let key = load::content_key(book);
        let lock = || self.0.recent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = &key
            && let Some((_, _, content, text)) = lock()
                .iter()
                .find(|(id, k, _, _)| *id == book.id && k == key)
        {
            return Ok((Arc::clone(content), Arc::clone(text)));
        }
        let content = load::load(
            self.library(),
            &self.0.registry,
            &ReadLimits::default(),
            book,
        )
        .map_err(|e| match e {
            load::LoadError::NeedsRescan(reason) => {
                tracing::info!(book_id = book.id, reason = ?reason, "the book needs a rescan");
                AppError::FileMissing
            }
            load::LoadError::Unreadable(reason) => AppError::Unreadable(reason),
            load::LoadError::Protected(scheme) => AppError::Protected(scheme),
        })?;
        let content = Arc::new(content);
        let text = Arc::new(OnceLock::new());
        if let Some(key) = key {
            let mut recent = lock();
            recent.retain(|(id, _, _, _)| *id != book.id);
            recent.push_back((book.id, key, Arc::clone(&content), Arc::clone(&text)));
            while recent.len() > RECENT_BOOKS {
                recent.pop_front();
            }
        }
        Ok((content, text))
    }

    /// Locks out other saves of the settings page while `config.toml` is checked and
    /// written.
    pub(crate) fn save_lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0.save.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drops the parsed books kept in memory (after the content cache was cleared).
    pub(crate) fn forget_loaded_books(&self) {
        self.0
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// The library statistics, cached until the next scan.
    pub(crate) fn library_stats(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<Arc<LibraryStats>, AppError> {
        let generation = scan_generation(conn)?;
        let stats = self
            .0
            .stats
            .get(generation, conn, |conn| library_stats(conn).map(Arc::new))?;
        self.0.identical.set(generation, stats.duplicates);
        Ok(stats)
    }

    /// The counts of identical copies, cached until the next scan.
    pub(crate) fn identical_copies(
        &self,
        conn: &rusqlite::Connection,
    ) -> Result<DuplicateSummary, AppError> {
        let generation = scan_generation(conn)?;
        self.0.identical.get(generation, conn, identical_summary)
    }

    /// Runs `f` with a pooled read connection on a blocking thread, in the request's
    /// span.
    pub(crate) async fn db<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let pool = self.0.pool.clone();
        blocking(move || f(&*pool.get()?)).await?
    }

    /// Runs `f` on a blocking thread with the parser stack and a pooled index
    /// connection, in the request's span, for work that may load a book and use the
    /// user-data database.
    ///
    /// `f` locks [`userdata`](Self::userdata) itself, only around its database calls:
    /// never while a book is loaded or parsed.
    pub(crate) async fn user_db<T: Send + 'static>(
        &self,
        f: impl FnOnce(&AppState, &rusqlite::Connection) -> Result<T, AppError> + Send + 'static,
    ) -> Result<T, AppError> {
        let state = self.clone();
        blocking(move || {
            crate::format::run_with_parser_stack(|| {
                let index = state.0.pool.get()?;
                f(&state, &index)
            })
        })
        .await?
    }
}

/// Runs `f` on a blocking thread in the caller's span (see [`in_current_span`]).
///
/// A panic in `f` becomes [`AppError::Internal`]; the panic hook has logged it.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    Ok(tokio::task::spawn_blocking(in_current_span(f)).await?)
}

/// The request body limit of the annotation write routes: the longest note, at up to
/// 12 bytes per code point (a UTF-8 sequence percent-encoded in a form, or a
/// surrogate pair escaped in JSON), plus room for the other fields.
pub fn write_body_limit(config: &AnnotationsConfig) -> usize {
    (config.max_note_length as usize + 256) * 12 + 4096
}

/// Middleware: limits the body of a user write to [`write_body_limit`] of the current
/// `[annotations]` settings.
///
/// A body over the limit is refused with `413 Payload Too Large`: at once if its
/// `Content-Length` says so, otherwise by the extractor that reads it (axum maps the
/// [`Limited`](http_body_util::Limited) error to 413).
async fn limit_write_body(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let limit = write_body_limit(&state.config().annotations);
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > limit as u64) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Failed to buffer the request body",
        )
            .into_response();
    }
    let (parts, body) = req.into_parts();
    let body = Body::new(http_body_util::Limited::new(body, limit));
    next.run(Request::from_parts(parts, body)).await
}

/// Checks the bind safety rule and listens on the configured address and fixed port.
///
/// The returned listener is non-blocking, ready for [`serve`].
pub fn bind(server: &ServerConfig, auth: Auth) -> Result<std::net::TcpListener, WebError> {
    security::check_bind(server.bind, auth)?;
    let addr = SocketAddr::new(server.bind, server.port);
    let listener = std::net::TcpListener::bind(addr).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AddrInUse {
            WebError::PortInUse(addr)
        } else {
            WebError::Bind { addr, error }
        }
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|error| WebError::Bind { addr, error })?;
    Ok(listener)
}

/// The admin routes (rescan, the Dashboard with the maintenance, settings, profiles): `(path, handlers)`.
/// [`router`] builds the admin group from it, and the role tests try every path.
fn admin_routes(urls: &Urls) -> Vec<(String, MethodRouter<AppState>)> {
    vec![
        (urls.path("/scan"), post(routes::scan::rescan)),
        (
            urls.path("/showcase"),
            get(routes::showcase::marks).post(routes::showcase::save),
        ),
        (
            urls.settings(),
            get(routes::settings::page).post(routes::settings::save),
        ),
        (urls.dashboard(), get(routes::dashboard::page)),
        (
            urls.dashboard_action("reread"),
            post(routes::dashboard::reread),
        ),
        (
            urls.dashboard_action("content-cache"),
            post(routes::dashboard::clear_content_cache),
        ),
        (
            urls.dashboard_action("export"),
            post(routes::dashboard::export),
        ),
        (urls.dashboard_log(), get(routes::dashboard::log)),
        (urls.dashboard_hub(), get(routes::dashboard_hub::page)),
        (
            urls.settings_action("server"),
            get(routes::server_settings::page).post(routes::server_settings::save),
        ),
        (
            urls.settings_action("restart"),
            post(routes::server_settings::restart),
        ),
        (
            urls.settings_action("copy"),
            post(routes::server_settings::copy),
        ),
        (
            urls.settings_hub(),
            get(routes::hub_settings::page).post(routes::hub_settings::save),
        ),
        (
            urls.dashboard_readers(),
            get(routes::readers::page).post(routes::readers::save),
        ),
        (
            urls.path("/settings/readers"),
            get(routes::readers::old_page),
        ),
        (
            urls.dashboard_letters(),
            get(routes::letters::page).post(routes::letters::save),
        ),
        (
            urls.settings_auto_letters(),
            get(routes::auto_letters::page).post(routes::auto_letters::save),
        ),
        (
            urls.manage_profiles(),
            get(routes::profiles::page).post(routes::profiles::add),
        ),
        (
            urls.path("/settings/profiles/{id}/{action}"),
            get(routes::profiles::confirm_delete).post(routes::profiles::manage),
        ),
    ]
}

/// Builds the app with all routes and security layers.
pub fn router(state: AppState) -> Router {
    let urls = state.urls();
    // The last route layer added runs first: auth, then the profile, then the role.
    let auth = || from_fn_with_state(state.clone(), security::require_auth);
    let profile = || from_fn_with_state(state.clone(), profile::require_profile);

    let public = Router::new().route(&urls.path("/assets/{*path}"), get(assets::serve));
    // The picker and the login need no profile (they are where one is chosen) and sit
    // outside the auth slot (a remote request without a session must reach the login);
    // they send remote requests to the login themselves.
    let picker = Router::new()
        .route(&urls.path("/profiles"), get(routes::profiles::picker))
        .route(
            &urls.path("/profiles/{id}/select"),
            post(routes::profiles::select),
        )
        .route(
            &urls.path("/profiles/{id}/pin"),
            get(routes::profiles::pin_page).post(routes::profiles::pin),
        )
        .route(&urls.path("/login"), get(routes::login::picker))
        .route(
            &urls.path("/login/{id}"),
            get(routes::login::form).post(routes::login::login),
        );
    let read = Router::new()
        .route(&urls.home(), get(routes::library::home))
        .route(&urls.bookshelf(), get(routes::library::bookshelf))
        .route(&urls.explore(), get(routes::library::explore))
        .route(&urls.path("/authors"), get(routes::library::authors))
        .route(&urls.path("/author/{id}"), get(routes::library::author))
        .route(&urls.path("/folder"), get(routes::library::folder))
        .route(&urls.path("/book/{id}"), get(routes::book::card))
        .route(&urls.path("/cover/{id}"), get(routes::book::cover))
        .route(&urls.path("/book/{id}/read"), get(routes::read::read))
        .route(&urls.path("/book/{id}/find"), get(routes::find::find))
        .route(
            &urls.path("/book/{id}/annotations"),
            get(routes::annotations::lists),
        )
        .route(
            &urls.path("/book/{id}/image/{image}"),
            get(routes::read::image),
        )
        .route(&urls.path("/search"), get(routes::search::search))
        .route(&urls.path("/errors"), get(routes::library::errors))
        .route(&urls.path("/stats"), get(routes::stats::stats))
        .route(&urls.path("/books"), get(routes::stats::books))
        .route(&urls.path("/duplicates"), get(routes::stats::duplicates))
        .route(&urls.path("/scan/status"), get(routes::scan::status))
        .route(
            &urls.path("/sidebar/authors"),
            get(routes::sidebar::authors),
        )
        .route(
            &urls.path("/sidebar/author/{id}"),
            get(routes::sidebar::author),
        )
        .route(&urls.path("/sidebar/folder"), get(routes::sidebar::folder))
        .route(&urls.my_profile(), get(routes::profiles::my_profile))
        .route(&urls.profile_devices(), get(routes::hub::page))
        .route(&urls.profile_hub(), get(routes::hub::old_page))
        .route(&urls.path("/book/{id}/hub"), get(routes::shelf::progress))
        .route_layer(profile())
        .route_layer(auth());
    let admin = admin_routes(urls)
        .into_iter()
        .fold(Router::new(), |router, (path, handlers)| {
            router.route(&path, handlers)
        })
        .route_layer(from_fn_with_state(state.clone(), profile::require_admin))
        .route_layer(profile())
        .route_layer(auth());
    // User writes (annotations, reading position, the own profile): behind the Origin
    // check like every POST, and with a body limit derived from the configured lengths.
    let writes = Router::new()
        .route(
            &urls.path("/book/{id}/annotations"),
            post(routes::annotations::create),
        )
        .route(
            &urls.path("/annotation/{id}/note"),
            post(routes::annotations::note),
        )
        .route(
            &urls.path("/annotation/{id}/delete"),
            post(routes::annotations::delete),
        )
        .route(
            &urls.path("/book/{id}/position"),
            post(routes::annotations::position),
        )
        .route(
            &urls.path("/book/{id}/finished"),
            post(routes::annotations::finished),
        )
        .route(
            &urls.path("/reading/clear"),
            post(routes::annotations::clear_reading),
        )
        .route(&urls.leave_profile(), post(routes::profiles::leave))
        .route(&urls.logout(), post(routes::profiles::leave))
        .route(&urls.my_profile(), post(routes::profiles::save_my_profile))
        .route(&urls.profile_devices(), post(routes::hub::save))
        .route(&urls.path("/book/{id}/hub"), post(routes::shelf::save))
        .route(
            &urls.profile_settings(),
            post(routes::profiles::save_settings),
        )
        .route_layer(profile())
        .route_layer(auth())
        // Not `DefaultBodyLimit::max`: that is fixed when the router is built, and the
        // settings page can raise `max_note_length` at run time.
        .layer(from_fn_with_state(state.clone(), limit_write_body))
        .layer(DefaultBodyLimit::disable());

    let mut app = public.merge(picker).merge(read).merge(admin).merge(writes);
    if let Some(prefix) = urls.prefix() {
        app = app.route(prefix, get(routes::library::to_home));
    }
    with_layers(app, state)
}

/// Adds the fallback and the layers every request passes through to the routes `app`.
fn with_layers(app: Router<AppState>, state: AppState) -> Router {
    let trace = trace::TraceSettings {
        assets: state.urls().path("/assets/{*path}").into(),
        slow: state.0.slow_request,
    };
    // The last layer added runs first: the request span, headers, Host, reach, Origin,
    // error pages; a panic is caught inside, so it gets the error page and the request id.
    app.fallback(error::not_found)
        .layer(from_fn(trace::catch_panics))
        .layer(from_fn_with_state(state.clone(), error::render_errors))
        .layer(from_fn_with_state(state.clone(), security::check_origin))
        .layer(from_fn_with_state(state.clone(), security::classify_reach))
        .layer(from_fn_with_state(state.clone(), security::check_host))
        .layer(from_fn(security::security_headers))
        .layer(from_fn_with_state(trace, trace::trace_requests))
        .with_state(state)
}

/// Serves `router` on `listener` until `shutdown` completes, then lets open requests
/// finish. Each request carries its TCP peer address, which tells requests from this
/// computer from those of other devices.
pub async fn serve(
    listener: std::net::TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener)?;
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// The address to show to the user for a listening address: loopback stays as is, and
/// an unspecified address is shown as `127.0.0.1`.
pub fn display_url(server: &ServerConfig, urls: &Urls) -> String {
    let ip = server.bind.to_canonical();
    let host = match ip {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V6(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    format!("http://{host}:{}{}", server.port, urls.home())
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::logging::capture::Capture;

    /// A threshold no test request reaches.
    const SLOW_REQUEST_FOR_TESTS: Duration = Duration::from_secs(10);

    /// The threshold of the level tests; `/slow` takes longer, the other test routes
    /// stay far below it even on a loaded machine.
    const SLOW_FOR_TESTS: Duration = Duration::from_millis(500);

    /// The state of an empty library with the default config.
    fn test_state(slow: Duration) -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        crate::storage::open_writer(&library.db_path()).unwrap();
        let pool = crate::storage::open_read_pool(&library.db_path(), 1).unwrap();
        let scan = Arc::new(BackgroundScan::new(library.clone(), Vec::new()));
        let state = AppState::new(library, &Config::default(), pool, scan).with_slow_request(slow);
        (dir, state)
    }

    /// Test-only routes behind the layers of the real app: any status, a slow answer,
    /// a panic, a stand-in for the assets.
    fn test_app(state: AppState) -> Router {
        use axum::extract::Path;
        let routes = Router::new()
            .route(
                "/status/{code}",
                get(|Path(code): Path<u16>| async move { StatusCode::from_u16(code).unwrap() }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(SLOW_FOR_TESTS + Duration::from_millis(100)).await;
                    "done"
                }),
            )
            .route(
                "/panic",
                get(|| async {
                    if true {
                        panic!("a bug in a handler");
                    }
                    "unreachable"
                }),
            )
            .route("/assets/{*path}", get(|| async { "body {}" }));
        local(with_layers(routes, state))
    }

    /// `app` with requests from this computer (a loopback peer).
    fn local(app: Router) -> Router {
        app.layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([127, 0, 0, 1], 50000)),
        ))
    }

    fn get_request(uri: &str) -> Request<Body> {
        Request::get(uri)
            .header(header::HOST, "localhost:8742")
            .body(Body::empty())
            .unwrap()
    }

    /// The log line of the request to route template `route` ending with `status`.
    fn end_line(log: &str, route: &str, status: u16) -> String {
        log.lines()
            .find(|l| {
                l.contains(&format!(" route={route}}}"))
                    && l.contains(&format!(" status={status} "))
            })
            .unwrap_or_else(|| panic!("no line for {route} {status} in\n{log}"))
            .to_owned()
    }

    /// Sends panics to the log as the binary does, and still to the default hook so
    /// failing tests stay readable.
    fn log_panics() {
        static HOOK: std::sync::Once = std::sync::Once::new();
        HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                crate::logging::log_panic(info);
                previous(info);
            }));
        });
    }

    #[tokio::test]
    async fn request_end_events_have_levels_by_status_and_time() {
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("shelfgauge=trace"));
        let (_dir, state) = test_state(SLOW_FOR_TESTS);
        let app = test_app(state);
        for uri in [
            "/status/200",
            "/status/404",
            "/status/503",
            "/slow",
            "/assets/style.css",
            "/unknown?q=secret",
        ] {
            app.clone().oneshot(get_request(uri)).await.unwrap();
        }
        let log = capture.text();
        let ok = end_line(&log, "/status/{code}", 200);
        assert!(ok.contains(" DEBUG ") && ok.contains("method=GET"), "{ok}");
        assert!(ok.contains("latency_ms="), "{ok}");
        assert!(end_line(&log, "/status/{code}", 404).contains(" DEBUG "));
        let failed = end_line(&log, "/status/{code}", 503);
        assert!(failed.contains(" WARN ") && failed.contains("request failed"));
        let slow = end_line(&log, "/slow", 200);
        assert!(
            slow.contains(" INFO ") && slow.contains("slow request"),
            "{slow}"
        );
        assert!(end_line(&log, "/assets/{*path}", 200).contains(" TRACE "));
        let unmatched = end_line(&log, "-", 404);
        assert!(unmatched.contains(" DEBUG "), "{unmatched}");
        assert!(
            !log.contains("secret") && !log.contains("/unknown"),
            "{log}"
        );
        // Ids are distinct per request.
        let ids: std::collections::HashSet<&str> = log
            .lines()
            .filter_map(|l| l.split("request{id=").nth(1)?.split(' ').next())
            .collect();
        assert_eq!(ids.len(), 6, "{log}");
    }

    #[tokio::test]
    async fn default_filter_shows_only_failed_and_slow_requests() {
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("warn,shelfgauge=info"));
        let (_dir, state) = test_state(SLOW_FOR_TESTS);
        let app = test_app(state);
        for uri in ["/status/200", "/status/404", "/status/500", "/slow"] {
            app.clone().oneshot(get_request(uri)).await.unwrap();
        }
        let log = capture.text();
        assert_eq!(log.lines().count(), 2, "{log}");
        end_line(&log, "/status/{code}", 500);
        end_line(&log, "/slow", 200);
    }

    #[tokio::test]
    async fn handler_panics_answer_500_with_the_request_id() {
        log_panics();
        let capture = Capture::default();
        let _log = tracing::dispatcher::set_default(&capture.dispatch("shelfgauge=info"));
        let (_dir, state) = test_state(SLOW_REQUEST_FOR_TESTS);
        let app = test_app(state);

        let response = app.clone().oneshot(get_request("/panic")).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert!(
            response
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("Internal error"), "{body}");
        let id = body
            .split("Error id <code>")
            .nth(1)
            .and_then(|rest| rest.split("</code>").next())
            .unwrap_or_else(|| panic!("no error id in {body}"));
        assert!(!body.contains("a bug in a handler"), "{body}");

        let log = capture.text();
        let panic = log
            .lines()
            .find(|l| l.contains("panicked"))
            .unwrap_or_else(|| panic!("no panic line in\n{log}"));
        assert!(panic.contains(" ERROR "), "{panic}");
        assert!(
            panic.contains(&format!("request{{id={id} method=GET route=/panic}}")),
            "{panic}"
        );
        assert!(panic.contains("a bug in a handler"), "{panic}");
        assert!(end_line(&log, "/panic", 500).contains(&format!("id={id} ")));

        // The server keeps serving.
        let response = app.oneshot(get_request("/status/204")).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    /// The internal error page names the request id; other error pages do not.
    #[tokio::test]
    async fn only_the_internal_error_page_shows_the_request_id() {
        let (_dir, state) = test_state(SLOW_REQUEST_FOR_TESTS);
        let app = local(with_layers(
            Router::new()
                .route(
                    "/broken",
                    get(|| async { Err::<(), _>(AppError::Internal("detail".into())) }),
                )
                .route(
                    "/unreadable",
                    get(|| async { Err::<(), _>(AppError::Unreadable("bad".into())) }),
                ),
            state,
        ));
        let body = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app.oneshot(get_request(uri)).await.unwrap();
                let body = response.into_body().collect().await.unwrap().to_bytes();
                String::from_utf8(body.to_vec()).unwrap()
            }
        };
        assert!(body("/broken").await.contains("Error id <code>"));
        assert!(!body("/unreadable").await.contains("Error id"));
        assert!(!body("/nowhere").await.contains("Error id"));
    }

    /// A reader gets 403 on every admin route (both methods), so a new admin route is
    /// covered without changing this test.
    #[tokio::test]
    async fn readers_are_refused_on_every_admin_route() {
        let (_dir, state) = test_state(SLOW_REQUEST_FOR_TESTS);
        let token = {
            let conn = state.userdata().lock();
            let reader = crate::profiles::store::create(
                &conn,
                "Reader",
                0,
                crate::profiles::Role::Reader,
                0,
            )
            .unwrap();
            crate::profiles::session::create(
                &conn,
                reader.id,
                crate::profiles::session::Level::Local,
                false,
                0,
            )
            .unwrap()
        };
        let paths: Vec<String> = admin_routes(state.urls())
            .into_iter()
            .map(|(path, _)| path.replace("{id}", "1").replace("{action}", "delete"))
            .collect();
        assert!(paths.len() >= 7, "{paths:?}");
        let app = local(router(state));
        for path in paths {
            let mut refused = 0;
            for method in ["GET", "POST"] {
                let request = Request::builder()
                    .method(method)
                    .uri(&path)
                    .header(header::HOST, "localhost:8742")
                    .header(header::ORIGIN, "http://localhost:8742")
                    .header(
                        header::COOKIE,
                        format!("shelfgauge-profile={}", token.as_str()),
                    )
                    .body(Body::empty())
                    .unwrap();
                let status = app.clone().oneshot(request).await.unwrap().status();
                assert!(
                    status == StatusCode::FORBIDDEN || status == StatusCode::METHOD_NOT_ALLOWED,
                    "{method} {path}: {status}"
                );
                refused += usize::from(status == StatusCode::FORBIDDEN);
            }
            assert!(refused > 0, "{path}");
        }
    }

    /// Error pages that no route produces yet render with the layout and the right status.
    #[tokio::test]
    async fn error_pages() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        crate::storage::open_writer(&library.db_path()).unwrap();
        let pool = crate::storage::open_read_pool(&library.db_path(), 1).unwrap();
        let mut config = Config::default();
        config.server.base_path = "/books".to_owned();
        config.validate().unwrap();
        let scan = Arc::new(BackgroundScan::new(library.clone(), Vec::new()));
        let state = AppState::new(library, &config, pool, scan);
        let app = Router::new()
            .route(
                "/missing",
                get(|| async { Err::<(), _>(AppError::FileMissing) }),
            )
            .route(
                "/broken",
                get(|| async { Err::<(), _>(AppError::Internal("secret detail".into())) }),
            )
            .layer(from_fn_with_state(state.clone(), error::render_errors))
            .with_state(state);

        for (uri, status, text, rescan) in [
            ("/missing", StatusCode::NOT_FOUND, "File not found", true),
            (
                "/broken",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
                false,
            ),
        ] {
            let request = Request::get(uri).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{uri}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(body.contains(text), "{body}");
            assert!(body.contains("href=\"/books/assets/style.css?v="), "{body}");
            assert_eq!(
                body.contains("Rescan the library</button>"),
                rescan,
                "{body}"
            );
            assert!(!body.contains("secret detail"), "{body}");
        }
    }
}
