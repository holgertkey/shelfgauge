//! What the library last heard of itself from its hub, kept in memory for the
//! Dashboard (V3 Phase 56.2), and the number of people waiting for an answer.
//!
//! The Dashboard never waits for the hub: it shows what is kept here with its time.
//! It is refreshed without polling: by the watcher when the mark of the library's
//! state in its held call moves ([`super::hub_sync`]), by every page that asks the hub
//! anyway, and in the background when the Dashboard is opened and the last question is
//! older than [`MAX_AGE`] seconds ([`ask_if_old`]).

use std::sync::atomic::Ordering;

use rusqlite::Connection;

use super::AppState;
use crate::annotations::now;
use crate::hub::AccountId;
use crate::hub_client::store::{self, HubLibrary};
use crate::hub_client::{ClientError, HubInfo, HubNotice, LibraryState, access, letters};
use crate::storage::StorageError;

/// How old (in seconds) the last question may be before opening the Dashboard asks
/// the hub again.
const MAX_AGE: i64 = 300;

/// The library on its hub, as last heard.
#[derive(Debug, Clone, Default)]
pub(crate) struct KeptHub {
    /// The library this is about (another registration starts anew).
    library: Option<AccountId>,
    /// Its state and when the hub said it.
    pub(crate) state: Option<(LibraryState, i64)>,
    /// When the hub was asked last, whatever came of it.
    asked_at: Option<i64>,
    /// Whether the last question failed.
    pub(crate) failed: bool,
    /// The operator's message to everyone.
    pub(crate) notice: Option<HubNotice>,
    /// Days the library may reply to a letter.
    reply_days: Option<u32>,
    /// The largest sealed letter in bytes.
    max_letter_bytes: Option<u32>,
    /// A question in the background is under way.
    asking: bool,
}

impl KeptHub {
    /// The library's state with the end of its time as a new library, while that lasts
    /// by the hub's last answer.
    pub(crate) fn new_until(&self) -> Option<(&LibraryState, i64)> {
        let (state, _) = self.state.as_ref()?;
        let until = state.probation_until.filter(|&until| until > now())?;
        Some((state, until))
    }
}

/// The people waiting for the admin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Waiting {
    /// Requests for the catalog without a decision.
    pub(crate) requests: usize,
    /// Conversations without a reply that the library may still answer.
    pub(crate) letters: usize,
}

impl Waiting {
    /// The number on the Dashboard's tab.
    pub(crate) fn total(self) -> usize {
        self.requests + self.letters
    }
}

impl AppState {
    /// Changes what is kept about `library`.
    fn keep_hub<T>(&self, library: &HubLibrary, f: impl FnOnce(&mut KeptHub) -> T) -> T {
        let mut kept = self.0.kept_hub.lock().unwrap_or_else(|e| e.into_inner());
        if kept.library != Some(library.library_id) {
            *kept = KeptHub {
                library: Some(library.library_id),
                ..KeptHub::default()
            };
        }
        f(&mut kept)
    }

    /// What is kept about `library`.
    pub(crate) fn kept_hub(&self, library: &HubLibrary) -> KeptHub {
        self.keep_hub(library, |kept| kept.clone())
    }

    /// Days `library` may reply to a letter, as its hub last said (else the default).
    pub(crate) fn reply_days(&self, library: &HubLibrary) -> u32 {
        self.keep_hub(library, |kept| kept.reply_days)
            .unwrap_or(letters::DEFAULT_REPLY_DAYS)
    }

    /// The largest sealed letter `library`'s hub takes, if it said.
    pub(crate) fn max_letter_bytes(&self, library: &HubLibrary) -> Option<u32> {
        self.keep_hub(library, |kept| kept.max_letter_bytes)
    }

    /// Keeps what `GET /api/info` of the library's hub said.
    pub(crate) fn note_hub_info(&self, library: &HubLibrary, info: &HubInfo) {
        self.keep_hub(library, |kept| {
            kept.notice = info.notice.clone();
            kept.reply_days = info.mail.as_ref().map(|m| m.library_reply_days);
            kept.max_letter_bytes = info.mail.as_ref().map(|m| m.max_letter_bytes);
        });
    }

    /// Keeps the library's state as its hub just said it.
    pub(crate) fn note_hub_state(&self, library: &HubLibrary, state: &LibraryState) {
        let at = now();
        self.keep_hub(library, |kept| {
            kept.state = Some((state.clone(), at));
            kept.asked_at = Some(at);
            kept.failed = false;
        });
    }

    /// Notes that the hub could not say the library's state (the last one stays).
    pub(crate) fn note_hub_failed(&self, library: &HubLibrary) {
        self.keep_hub(library, |kept| {
            kept.asked_at = Some(now());
            kept.failed = true;
        });
    }

    /// The number on the Dashboard's tab, as last counted.
    pub(crate) fn waiting(&self) -> usize {
        self.0.waiting.load(Ordering::Relaxed)
    }

    /// Counts who waits for the admin and keeps the number for the tab. It takes the
    /// connection, so a caller holding the lock of the user data passes its own.
    pub(crate) fn count_waiting(&self, conn: &Connection) -> Result<Waiting, StorageError> {
        let waiting = self.waiting_now(conn)?;
        self.0.waiting.store(waiting.total(), Ordering::Relaxed);
        Ok(waiting)
    }

    fn waiting_now(&self, conn: &Connection) -> Result<Waiting, StorageError> {
        if !super::hub_sync::hub_on(self) {
            return Ok(Waiting::default());
        }
        let Some(library) = store::library(conn)? else {
            return Ok(Waiting::default());
        };
        let reply_days = self.reply_days(&library);
        Ok(Waiting {
            requests: access::waiting(conn, now())?
                .iter()
                .filter(|r| r.decision.is_none())
                .count(),
            letters: letters::unanswered(conn, reply_days, now())?,
        })
    }
}

/// Asks the hub for the library's state and keeps the answer. Runs blocking HTTP.
pub(crate) fn ask(state: &AppState, library: &HubLibrary) -> Result<LibraryState, ClientError> {
    let answer = state
        .hub_client(&library.hub_url)
        .library_state(&library.token);
    match &answer {
        Ok(hub_state) => {
            tracing::debug!("asked the hub for the library's state");
            state.note_hub_state(library, hub_state);
        }
        Err(e) => {
            tracing::debug!(error = %e, "the hub did not tell the library's state");
            state.note_hub_failed(library);
        }
    }
    answer
}

/// Ends a question in the background, also when it panics.
struct Asking(AppState, HubLibrary);

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.keep_hub(&self.1, |kept| kept.asking = false);
    }
}

/// Asks the hub in the background when the last question is older than [`MAX_AGE`],
/// one question at a time; the caller does not wait.
pub(crate) fn ask_if_old(state: &AppState, library: &HubLibrary) {
    let due = state.keep_hub(library, |kept| {
        let due = !kept.asking && kept.asked_at.is_none_or(|at| now() - at > MAX_AGE);
        kept.asking |= due;
        due
    });
    if !due {
        return;
    }
    let asking = Asking(state.clone(), library.clone());
    tokio::spawn(super::blocking(move || {
        let Asking(state, library) = &asking;
        match state.hub_client(&library.hub_url).info() {
            Ok(info) => state.note_hub_info(library, &info),
            // The hub is away: one question is enough to know.
            Err(_) => return state.note_hub_failed(library),
        }
        if let Err(e) = ask(state, library)
            && let Err(e) = super::hub_sync::removed_as_unused(state, library, &e)
        {
            tracing::error!(error = %e, "cannot clear the hub data of a deleted library");
        }
    }));
}
