//! The library's recovery code on Settings → Hub (V3 Phase 48.1, concept section 3.7,
//! S36): making it and showing it once, the restore someone started (with
//! **Cancel**), the owner's notes after a restore, and restoring a lost library into
//! a fresh one. The code, its keys and the vault are handled only on the computer
//! with the library, never from another device.

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use shelfgauge_core::recovery::RecoveryCode;

use super::hub::{Outcome, call, configured_hub, version_refusal};
use super::{date, date_time};
use crate::annotations::now;
use crate::hub::address::normalize_label;
use crate::hub_client::store::HubLibrary;
use crate::hub_client::vault::{self, OwnerKeyError, Restore, Vault, VaultError};
use crate::hub_client::{ClientError, HubUrl, VaultState};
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
    /// The library was restored and does not hold the owner's notes yet.
    pub(crate) owner_key_missing: bool,
    /// When it was restored.
    pub(crate) restored: Option<String>,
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
    let (made, missing, restored, behind) = super::profiles::user(state, |_, conn| {
        let restored: Option<i64> = conn
            .query_row("SELECT restored_at FROM hub_library", [], |r| r.get(0))
            .ok()
            .flatten();
        let behind = vault::behind(conn, now()).map_err(|e| AppError::Internal(e.to_string()))?;
        Ok((
            vault::made_at(conn)?,
            vault::owner_key_missing(conn)?,
            restored,
            behind,
        ))
    })
    .await?;
    let pending = vault_state
        .and_then(|s| s.recovery)
        .map(|p| crate::web::layout::recovery_alert(p.ready_at));
    Ok(RecoveryView {
        // A code here that the hub no longer holds is forgotten at the next round.
        made: made.map(date),
        pending,
        owner_key_missing: missing,
        restored: restored.map(date),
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
         the books, open Settings, Hub, Restore a library from its recovery code. \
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

/// Brings the owner's notes back into a restored library with the owner's own code.
pub(crate) async fn owner_key(
    state: &AppState,
    library: &HubLibrary,
    text: &str,
) -> Result<Outcome, AppError> {
    let code = match RecoveryCode::parse(text) {
        Ok(code) => code,
        Err(e) => return Ok(Outcome::Refused(e.to_string())),
    };
    let (st, lib) = (state.clone(), library.clone());
    let result = blocking(move || {
        let client = st.hub_client(&lib.hub_url);
        vault::bring_back_owner_key(st.userdata(), &client, &lib, &code)
    })
    .await?;
    match result {
        Ok(generation) => {
            tracing::info!(generation, "the owner's personal key is back");
            state.ask_library_refresh();
            Ok(Outcome::Done("owner_key"))
        }
        Err(OwnerKeyError::Client(e)) if e.code() == Some("invalid_login") => Ok(Outcome::Refused(
            "This is not your recovery code (the owner's own, from My account on a phone)."
                .to_owned(),
        )),
        Err(OwnerKeyError::Client(e)) => Ok(Outcome::Refused(e.user_text())),
        Err(OwnerKeyError::NotTheOwner) => {
            Ok(Outcome::Refused(OwnerKeyError::NotTheOwner.to_string()))
        }
        Err(e) => Err(AppError::Internal(e.to_string())),
    }
}

/// Starts the owner's notes anew in a restored library, once confirmed.
pub(crate) async fn owner_anew(state: &AppState, confirmed: bool) -> Result<Outcome, AppError> {
    if !confirmed {
        return Ok(Outcome::Refused(
            "Tick the box to confirm that your earlier notes stay out of reach here.".to_owned(),
        ));
    }
    let st = state.clone();
    match blocking(move || vault::start_owner_anew(st.userdata())).await? {
        Ok(generation) => {
            tracing::info!(generation, "the owner's notes start anew");
            state.ask_library_refresh();
            Ok(Outcome::Done("owner_anew"))
        }
        Err(e @ OwnerKeyError::NotPulledYet) => Ok(Outcome::Refused(e.to_string())),
        Err(e) => Err(AppError::Internal(e.to_string())),
    }
}

/// What a refusal of the hub during a restore means for the person.
fn restore_refusal(e: &ClientError) -> String {
    match e.code() {
        Some("invalid_login") => {
            "The hub knows no library with this handle and code: check both (the code is \
             the library's, not a person's)."
                .to_owned()
        }
        Some("recovery_not_started") => {
            "The restore is no longer waiting on the hub: the library cancelled it, or it \
             was not finished in time. Start it again."
                .to_owned()
        }
        _ => e.user_text(),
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
    let fresh = super::profiles::user(state, |_, conn| Ok(vault::is_fresh(conn)?)).await?;
    if !fresh {
        return Ok(Outcome::Refused(VaultError::NotFresh.to_string()));
    }
    let info = match call(state, url.clone(), |c| c.info()).await? {
        Ok(info) => info,
        Err(e) => return Ok(Outcome::Refused(e.user_text())),
    };
    if let Some(refusal) = version_refusal(&info) {
        return Ok(Outcome::Refused(refusal));
    }
    let keys = vault::code_keys(&code);
    let (sent, login) = (handle.clone(), keys.login_key);
    let ready_at = match call(state, url.clone(), move |c| {
        c.start_library_recovery(&sent, &login)
    })
    .await?
    {
        Ok(at) => at,
        Err(e) => return Ok(Outcome::Refused(restore_refusal(&e))),
    };
    let now = now();
    let restore = Restore {
        hub_url: url.to_string(),
        handle,
        started_at: now,
        ready_at,
    };
    super::profiles::user(state, move |_, conn| {
        Ok(vault::note_restore(conn, &restore)?)
    })
    .await?;
    tracing::info!(ready_at, "a restore of a library was started");
    if ready_at <= now {
        return finish(state, &code).await;
    }
    Ok(Outcome::Done("restore_started"))
}

/// Finishes the restore that waits here with the code typed again.
pub(crate) async fn restore_finish(state: &AppState, text: &str) -> Result<Outcome, AppError> {
    let code = match RecoveryCode::parse(text) {
        Ok(code) => code,
        Err(e) => return Ok(Outcome::Refused(e.to_string())),
    };
    finish(state, &code).await
}

async fn finish(state: &AppState, code: &RecoveryCode) -> Result<Outcome, AppError> {
    let (pending, kept, fresh) = super::profiles::user(state, |_, conn| {
        Ok((
            vault::pending_restore(conn)?,
            vault::finished(conn)?,
            vault::is_fresh(conn)?,
        ))
    })
    .await?;
    let Some(pending) = pending else {
        return Ok(Outcome::Refused(
            "No restore waits here: start it below.".to_owned(),
        ));
    };
    if !fresh {
        return Ok(Outcome::Refused(VaultError::NotFresh.to_string()));
    }
    let url = HubUrl::parse(&pending.hub_url)
        .map_err(|e| AppError::Internal(format!("the kept hub address: {e}")))?;
    let keys = vault::code_keys(code);
    let (library, token, sealed) = match kept {
        Some(kept) => kept,
        None => {
            let (handle, login) = (pending.handle.clone(), keys.login_key);
            match call(state, url.clone(), move |c| {
                c.finish_library_recovery(&handle, &login)
            })
            .await?
            {
                Ok(done) => {
                    let (library, token, vault) = (done.library, done.token, done.vault);
                    let (l, t, v) = (library, token.clone(), vault.clone());
                    super::profiles::user(state, move |_, conn| {
                        Ok(vault::keep_finished(conn, &l, &t, &v)?)
                    })
                    .await?;
                    (library, token, vault)
                }
                Err(ClientError::Hub { code: c, .. }) if c == "recovery_pending" => {
                    return Ok(Outcome::Refused(format!(
                        "The hub hands the library out on {}; come back then.",
                        date_time(pending.ready_at)
                    )));
                }
                Err(e) => {
                    if e.code() == Some("recovery_not_started") {
                        super::profiles::user(state, |_, conn| Ok(vault::forget_restore(conn)?))
                            .await?;
                    }
                    return Ok(Outcome::Refused(restore_refusal(&e)));
                }
            }
        }
    };
    let opened = match Vault::open(&keys.vault_key, &sealed) {
        Ok(vault) => vault,
        Err(e) => return Ok(Outcome::Refused(e.to_string())),
    };
    let vault_key = keys.vault_key.clone();
    let result = super::profiles::user(state, move |_, conn| {
        Ok(vault::restore(
            conn,
            &opened,
            &vault_key,
            &library,
            &url,
            &token,
            now(),
        ))
    })
    .await?;
    match result {
        Ok(()) => {
            tracing::warn!("the library was restored from its recovery code");
            state.ask_library_refresh();
            Ok(Outcome::Done("restored"))
        }
        Err(VaultError::Storage(e)) => Err(AppError::Internal(e.to_string())),
        Err(e) => Ok(Outcome::Refused(e.to_string())),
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
