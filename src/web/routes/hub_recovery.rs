//! The library's recovery code on Settings → Hub (V3 Phase 48.1, concept section 3.7,
//! S36): making it and showing it once, the restore someone started (with
//! **Cancel**), and restoring a lost library into a fresh one. The code, its keys and the vault are handled only on the computer
//! with the library, never from another device.

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use shelfgauge_core::recovery::RecoveryCode;

use super::hub::{Outcome, call, configured_hub};
use super::{date, date_time};
use crate::annotations::now;
use crate::hub::address::normalize_label;
use crate::hub_client::store::HubLibrary;
use crate::hub_client::vault::{self, RestoreError, Started, VaultError};
use crate::hub_client::{ClientError, VaultState};
use crate::web::{AppError, AppState, blocking};

/// The code just made, shown once.
pub(crate) struct NewCode {
    /// The code in groups of four.
    pub(crate) grouped: String,
    /// A `data:` URL of the text file to keep.
    pub(crate) download: String,
    /// The file's name.
    pub(crate) file_name: String,
}

/// The library's recovery code as the page shows it.
#[derive(Default)]
pub(crate) struct RecoveryView {
    /// When the current code was made; `None`: the library has none yet.
    pub(crate) made: Option<String>,
    /// A restore someone started, in words.
    pub(crate) pending: Option<String>,
    /// The vault on the hub is behind this library, with why if an upload was refused.
    pub(crate) behind: Option<String>,
}

/// Restoring a lost library into this one, as the page shows it.
pub(crate) struct RestoreView {
    /// Whether this library may be restored into (not on a hub, no other profiles).
    pub(crate) fresh: bool,
    /// The hub's address of the form.
    pub(crate) hub_url: String,
    /// A restore that waits.
    pub(crate) pending: Option<PendingView>,
}

/// A restore that waits, as the page shows it.
pub(crate) struct PendingView {
    pub(crate) hub_url: String,
    pub(crate) handle: String,
    pub(crate) started: String,
    pub(crate) ready: String,
    /// Its delay is over (or the hub's answer is kept here already).
    pub(crate) ready_now: bool,
}

/// What the page shows of the code of `library`, with the vault's state on the hub
/// as just read (`None`: the hub could not be asked).
pub(crate) async fn recovery_view(
    state: &AppState,
    vault_state: Option<&VaultState>,
) -> Result<RecoveryView, AppError> {
    let (made, behind) = super::profiles::user(state, |_, conn| {
        let behind = vault::behind(conn, now()).map_err(|e| AppError::Internal(e.to_string()))?;
        Ok((vault::made_at(conn)?, behind))
    })
    .await?;
    let pending = vault_state
        .and_then(|s| s.recovery)
        .map(|p| crate::web::layout::recovery_alert(p.ready_at));
    Ok(RecoveryView {
        // A code here that the hub no longer holds is forgotten at the next round.
        made: made.map(date),
        pending,
        behind: behind.map(|error| match error {
            Some(error) => format!(
                "The library's vault on the hub is behind this library: the hub refused \
                 the last upload ({error}). A restore from the code would miss what \
                 changed since; shelfgauge tries again at every sync."
            ),
            None => "The library's vault on the hub is behind this library: it goes up \
                     with the next sync (within a few minutes)."
                .to_owned(),
        }),
    })
}

/// What the form that restores a lost library shows.
pub(crate) async fn restore_view(state: &AppState, hub_url: &str) -> Result<RestoreView, AppError> {
    let (fresh, pending, finished) = super::profiles::user(state, |_, conn| {
        Ok((
            vault::is_fresh(conn)?,
            vault::pending_restore(conn)?,
            vault::finished(conn)?.is_some(),
        ))
    })
    .await?;
    let now = now();
    Ok(RestoreView {
        fresh,
        hub_url: pending
            .as_ref()
            .map_or_else(|| hub_url.to_owned(), |p| p.hub_url.clone()),
        pending: pending.map(|p| PendingView {
            ready_now: finished || p.ready_at <= now,
            hub_url: p.hub_url,
            handle: p.handle,
            started: date_time(p.started_at),
            ready: date_time(p.ready_at),
        }),
    })
}

/// The text file of a new code.
fn code_file(code: &RecoveryCode, library: &HubLibrary, now: i64) -> NewCode {
    let text = format!(
        "shelfgauge: the library's recovery code\n\n\
         Library: @{handle} on {hub}\n\
         Code: {code}\n\
         Made: {made}\n\n\
         If this computer and every copy of the library's folder are lost, this code \
         restores the library on its hub: install shelfgauge on another computer with \
         the books, open Settings, Hub, Restore a library from its recovery code (or run \
         shelfgauge recovery restore {hub} {handle} <folder>). \
         Keep it as you would keep the library's folder: whoever holds it can take the \
         library over (after a delay the library sees), but no one's personal notes.\n",
        handle = library.handle,
        hub = library.hub_url,
        code = code.grouped(),
        made = date(now),
    );
    NewCode {
        grouped: code.grouped(),
        download: format!(
            "data:text/plain;charset=utf-8,{}",
            utf8_percent_encode(&text, NON_ALPHANUMERIC)
        ),
        file_name: format!("shelfgauge-{}-recovery-code.txt", library.handle),
    }
}

/// Makes a new recovery code for `library` and uploads its vault: the code to show
/// once, or a refusal for the page.
pub(crate) async fn make_code(
    state: &AppState,
    library: &HubLibrary,
) -> Result<Result<NewCode, String>, AppError> {
    let (st, lib) = (state.clone(), library.clone());
    let made = blocking(move || {
        let client = st.hub_client(&lib.hub_url);
        vault::make_code(st.userdata(), &client, &lib, now())
    })
    .await?;
    match made {
        Ok(code) => {
            tracing::info!("a new recovery code of the library was made");
            Ok(Ok(code_file(&code, library, now())))
        }
        Err(VaultError::Client(e)) => Ok(Err(match e.code() {
            Some("too_large") => "The library's vault is larger than the hub takes (its \
                                  operator's max_vault_bytes)."
                .to_owned(),
            _ => e.user_text(),
        })),
        Err(e) => Err(AppError::Internal(e.to_string())),
    }
}

/// Cancels a restore of `library` someone started.
pub(crate) async fn cancel(state: &AppState, library: &HubLibrary) -> Result<Outcome, AppError> {
    let token = library.token.clone();
    match call(state, library.hub_url.clone(), move |c| {
        c.cancel_library_recovery(&token)
    })
    .await?
    {
        Ok(()) | Err(ClientError::Hub { status: 404, .. }) => {
            state.set_library_recovery(None);
            tracing::warn!("a restore of the library was cancelled here");
            Ok(Outcome::Done("restore_cancelled"))
        }
        Err(e) => Ok(Outcome::Refused(e.user_text())),
    }
}

/// The outcome of a restore step that did not go on.
fn restore_outcome(e: RestoreError) -> Result<Outcome, AppError> {
    match e {
        RestoreError::Vault(VaultError::Storage(e)) => Err(AppError::Internal(e.to_string())),
        RestoreError::KeptUrl(e) => Err(AppError::Internal(e)),
        RestoreError::Pending(at) => Ok(Outcome::Refused(format!(
            "The hub hands the library out on {}; come back then.",
            date_time(at)
        ))),
        RestoreError::NotWaiting => Ok(Outcome::Refused(
            "No restore waits here: start it below.".to_owned(),
        )),
        e => Ok(Outcome::Refused(e.to_string())),
    }
}

/// Starts restoring the library `handle` of the configured hub with its code into
/// this fresh library; finishes at once when the hub has no delay.
pub(crate) async fn restore_start(
    state: &AppState,
    handle: &str,
    text: &str,
) -> Result<Outcome, AppError> {
    let Some(url) = configured_hub(state) else {
        return Ok(Outcome::Refused(
            "Enter the hub's address first.".to_owned(),
        ));
    };
    let Some(handle) = normalize_label(handle) else {
        return Ok(Outcome::Refused(super::hub::NAME_RULES.to_owned()));
    };
    let code = match RecoveryCode::parse(text) {
        Ok(code) => code,
        Err(e) => return Ok(Outcome::Refused(e.to_string())),
    };
    let (st, client) = (state.clone(), state.hub_client(&url));
    match blocking(move || vault::start_restore(st.userdata(), &client, &handle, &code, now()))
        .await?
    {
        Ok(Started::Waiting(_)) => Ok(Outcome::Done("restore_started")),
        Ok(Started::Restored) => {
            state.ask_library_refresh();
            Ok(Outcome::Done("restored"))
        }
        Err(e) => restore_outcome(e),
    }
}

/// Finishes the restore that waits here with the code typed again.
pub(crate) async fn restore_finish(state: &AppState, text: &str) -> Result<Outcome, AppError> {
    let code = match RecoveryCode::parse(text) {
        Ok(code) => code,
        Err(e) => return Ok(Outcome::Refused(e.to_string())),
    };
    let st = state.clone();
    let clients = state.clone();
    match blocking(move || {
        vault::finish_restore(st.userdata(), |url| clients.hub_client(url), &code, now())
    })
    .await?
    {
        Ok(()) => {
            state.ask_library_refresh();
            Ok(Outcome::Done("restored"))
        }
        Err(e) => restore_outcome(e),
    }
}

/// Forgets the restore that waits here.
pub(crate) async fn restore_forget(state: &AppState) -> Result<Outcome, AppError> {
    let forgotten = super::profiles::user(state, |_, conn| {
        // Once the hub handed the library out, its new token exists only here.
        if vault::finished(conn)?.is_some() {
            return Ok(false);
        }
        vault::forget_restore(conn)?;
        Ok(true)
    })
    .await?;
    Ok(if forgotten {
        Outcome::Done("restore_forgotten")
    } else {
        Outcome::Refused(
            "The hub has handed the library out already: finish the restore with the code \
             (the library's new token is kept only here)."
                .to_owned(),
        )
    })
}
