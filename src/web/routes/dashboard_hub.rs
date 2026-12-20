//! Dashboard → Hub (V3 Phase 56.2): the library as its hub sees it now, asked live:
//! what it stores against its quotas, its probation, the day's traffic with other
//! libraries, the operator's message and what the operator did, with the reasons. What
//! is set is on Settings → Hub ([`super::hub_settings`]), which shows a suspension too.

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};

use super::hub::call;
use super::{date, date_time, render};
use crate::hub_client::HubLending;
use crate::hub_client::store::{self, HubLibrary};
use crate::web::layout::{Layout, Section, SidebarMode};
use crate::web::profile::CurrentProfile;
use crate::web::sidebar::{self, Focus};
use crate::web::{AppError, AppState};

#[derive(Template)]
#[template(path = "dashboard_hub.html")]
struct DashboardHubPage {
    layout: Layout,
    /// `@mylib` and the hub's address, when the library is on one.
    library: Option<(String, String)>,
    on_hub: OnHubView,
}

/// The library on the hub it uses now: none also while `[hub] url` is empty (then the
/// library makes no call, S38).
pub(super) async fn used_library(state: &AppState) -> Result<Option<HubLibrary>, AppError> {
    if !crate::web::hub_sync::hub_on(state) {
        return Ok(None);
    }
    super::hub::hub_library(state).await
}

/// `GET /dashboard/hub` (admin).
pub(crate) async fn page(
    State(state): State<AppState>,
    current: CurrentProfile,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mode = SidebarMode::from_headers(&headers);
    let mut library = used_library(&state).await?;
    let on_hub = match &library {
        Some(library) => on_hub_view(&state, library).await?,
        None => OnHubView::default(),
    };
    if on_hub.removed {
        library = None;
    }
    let s = state.clone();
    let layout = state
        .db(move |conn| {
            Ok(Layout::new(
                &s,
                &current,
                "The library on the hub",
                sidebar::build(conn, &s, mode, &Focus::None)?,
            )
            .in_section(Section::Dashboard))
        })
        .await?;
    let page = DashboardHubPage {
        layout,
        library: library.map(|l| (format!("@{}", l.handle), l.hub_url.to_string())),
        on_hub,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], render(&page)?).into_response())
}

/// The library on its hub as the page shows it: the operator's message, the
/// suspension, the quotas and what the operator did, with the reasons.
#[derive(Debug, Default)]
pub(super) struct OnHubView {
    /// Why the hub could not tell.
    pub(super) error: Option<String>,
    /// The operator's message to everyone, with its date.
    pub(super) hub_notice: Option<(String, String)>,
    pub(super) suspended: bool,
    /// `Stored: 12.0 MiB of 1.0 GiB`, `Books: 3 of 300`, `Accounts: 2 of 16`, then
    /// today's traffic with other libraries.
    pub(super) usage: Vec<String>,
    /// Newest first.
    pub(super) notices: Vec<OperatorNoticeView>,
    /// Probation and the deletion as unused, one sentence each (V3 Phase 44).
    pub(super) standing: Vec<String>,
    /// Whether the library can no longer change its handle (it was used).
    pub(super) handle_held: bool,
    /// The names of deleted members nobody gets yet: `olga until 3 Jun 2027`.
    pub(super) held_names: Vec<String>,
    /// What the hub allows between libraries (`Some(None)`: nothing; `None`: it could
    /// not tell).
    pub(super) lending: Option<Option<HubLending>>,
    /// The hub deleted the library as unused: its hub data here was just cleared.
    pub(super) removed: bool,
}

/// One action of the operator.
#[derive(Debug)]
pub(super) struct OperatorNoticeView {
    when: String,
    text: String,
    reason: String,
}

/// A byte count as `12.0 MiB`.
pub(super) fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `used of max` (`max` 0: no limit).
pub(super) fn of(used: String, max: u64, max_text: impl Fn(u64) -> String) -> String {
    match max {
        0 => format!("{used} (no limit)"),
        max => format!("{used} of {}", max_text(max)),
    }
}

/// What an operator notice says, with the account's profile name when it is known.
fn notice_text(notice: &crate::hub_client::OperatorNotice, names: &[(String, String)]) -> String {
    let who = || {
        let name = (notice.account.as_deref())
            .and_then(|id| names.iter().find(|(account, _)| account == id))
            .map(|(_, name)| name.clone());
        match name {
            Some(name) => format!("The account of {name}"),
            None => "An account of the library".to_owned(),
        }
    };
    match notice.kind.as_str() {
        "suspended" => "The hub's operator suspended the library: it and its members can only \
                        read and export for now."
            .to_owned(),
        "resumed" => "The hub's operator lifted the library's suspension.".to_owned(),
        "takedown" => format!(
            "The hub's operator took a book down ({}); it cannot be sent to the hub again.",
            notice.detail.trim_start_matches("publication=")
        ),
        "quota" => format!(
            "The hub's operator changed the library's quotas ({}).",
            notice.detail
        ),
        "account_suspended" => format!("{} was suspended: it can only read and export.", who()),
        "account_resumed" => format!("{} is no longer suspended.", who()),
        "account_deleted" => format!("{} was deleted by the hub's operator.", who()),
        "probation_ended" => "The hub's operator ended the library's probation.".to_owned(),
        "probation_extended" => format!(
            "The hub's operator extended the library's probation{}.",
            (notice.detail.strip_prefix("until="))
                .and_then(|at| at.parse::<i64>().ok())
                .map(|at| format!(" until {}", date(at)))
                .unwrap_or_default()
        ),
        "established" => {
            "The library is established on the hub: should it ever be deleted there, its \
             handle is not given to another library soon."
                .to_owned()
        }
        "unestablished" => "The hub's operator took the library's established status away: it is \
             established again after another month online."
            .to_owned(),
        "keys_reset" => "The hub's operator removed the library's keys and card, as asked: the \
                         library published new ones; people who looked the library up before \
                         are warned that its keys changed."
            .to_owned(),
        other => format!("The hub's operator: {other}."),
    }
}

/// The lines about today's traffic with other libraries (V3 Phase 56): what the library received and sent, and its requests the hub
/// refused by a limit, by reason. Never what its people did: the hub does not send
/// it.
fn today_lines(today: &crate::hub::operator::LibraryDay) -> Vec<String> {
    let mut lines = vec![format!(
        "Today with other libraries: {} requests and letters received, {} answers sent, \
         {} replies to letters, {} automatic letters, {} reads of your catalog, {} books \
         shared, {} reads of them",
        today.mailbox_received,
        today.replies,
        today.letters_replied,
        today.letters_automatic,
        today.audience_reads,
        today.copies_shared,
        today.shared_reads
    )];
    if !today.refused.is_empty() {
        let reasons: Vec<String> = (today.refused.iter())
            .map(|(code, n)| format!("{} {n}", refusal_text(code)))
            .collect();
        lines.push(format!(
            "Refused by the hub's limits today: {}",
            reasons.join(", ")
        ));
    }
    lines
}

/// A limit refusal's error code in words.
fn refusal_text(code: &str) -> &str {
    match code {
        "rate_limited" => "too many requests",
        "quota_exceeded" => "over the quota",
        "hub_full" => "the hub full",
        "too_large" => "too large",
        "device_limit" => "too many devices",
        "invite_limit" => "too many invites",
        "mailbox_full" => "a full mailbox",
        "mail_limit" => "too many letters",
        "library_limit" => "too many libraries",
        "book_limit" => "too many book requests",
        other => other,
    }
}

/// The library as its hub sees it (one call each to `/api/info` and
/// `/api/library/state`).
pub(super) async fn on_hub_view(
    state: &AppState,
    library: &HubLibrary,
) -> Result<OnHubView, AppError> {
    let (url, token) = (library.hub_url.clone(), library.token.clone());
    let fetched = call(state, url, move |c| {
        Ok((c.info()?, c.library_state(&token)?))
    })
    .await?;
    let (info, hub_state) = match fetched {
        Ok(fetched) => fetched,
        Err(e) => {
            state.note_hub_failed(library);
            let removed = {
                let (state, library, e) = (state.clone(), library.clone(), e.clone());
                crate::web::blocking(move || {
                    crate::web::hub_sync::removed_as_unused(&state, &library, &e)
                })
                .await??
            };
            if removed {
                return Ok(OnHubView {
                    removed: true,
                    ..OnHubView::default()
                });
            }
            return Ok(OnHubView {
                error: Some(e.user_text()),
                ..OnHubView::default()
            });
        }
    };
    state.note_hub_info(library, &info);
    state.note_hub_state(library, &hub_state);
    if library.unused_delete_at != hub_state.unused_delete_at {
        let at = hub_state.unused_delete_at;
        super::profiles::user(state, move |_, conn| {
            Ok(store::set_unused_delete_at(conn, at)?)
        })
        .await?;
    }
    let mut standing = Vec::new();
    if let Some(at) = hub_state.unused_delete_at {
        standing.push(format!(
            "Nobody has used the library on the hub yet: it will be deleted on {} unless \
             someone signs in on a device or a book is sent to a phone.",
            date(at)
        ));
    }
    if let Some(until) = hub_state.probation_until {
        standing.push(format!(
            "New on the hub: until {} it may store less and invite fewer people (shown \
             above).",
            date(until)
        ));
    }
    let held_names = (hub_state.held_names.iter())
        .map(|h| match h.until {
            Some(until) => format!("{} until {}", h.name, date(until)),
            None => format!("{} for good", h.name),
        })
        .collect();
    let names: Vec<(String, String)> = super::profiles::user(state, |_, conn| {
        let mut names = Vec::new();
        for account in store::accounts(conn)? {
            if let (Some(id), Some(profile)) = (
                account.account,
                crate::profiles::store::get(conn, account.profile)?,
            ) {
                names.push((id.to_string(), profile.name));
            }
        }
        Ok(names)
    })
    .await?;
    let usage = &hub_state.usage;
    let quotas = &hub_state.quotas;
    let mut usage_lines = vec![
        format!("Stored: {}", of(size(usage.bytes), quotas.max_bytes, size)),
        format!(
            "Books: {}",
            of(
                usage.publications.to_string(),
                quotas.max_publications,
                |n| n.to_string()
            )
        ),
        format!(
            "Accounts: {}",
            of(usage.accounts.to_string(), quotas.max_accounts, |n| n
                .to_string())
        ),
    ];
    usage_lines.extend(today_lines(&hub_state.today));
    Ok(OnHubView {
        error: None,
        hub_notice: info.notice.map(|n| (n.text, date(n.at))),
        suspended: hub_state.suspended,
        usage: usage_lines,
        notices: (hub_state.notices.iter().rev())
            .map(|n| OperatorNoticeView {
                when: date_time(n.at),
                text: notice_text(n, &names),
                reason: n.reason.clone(),
            })
            .collect(),
        standing,
        handle_held: hub_state.handle_held,
        held_names,
        lending: Some(info.lending),
        removed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todays_refusals_are_told_in_words() {
        let mut today = crate::hub::operator::LibraryDay {
            mailbox_received: 2,
            letters_replied: 1,
            letters_automatic: 4,
            ..Default::default()
        };
        assert_eq!(today_lines(&today).len(), 1, "no refusals, no line");
        today.refused.insert("rate_limited".into(), 3);
        today.refused.insert("mailbox_full".into(), 1);
        let lines = today_lines(&today);
        assert!(
            lines[0].contains("2 requests and letters received"),
            "{lines:?}"
        );
        assert!(
            lines[0].contains("1 replies to letters, 4 automatic letters"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            "Refused by the hub's limits today: a full mailbox 1, too many requests 3"
        );
    }
}
