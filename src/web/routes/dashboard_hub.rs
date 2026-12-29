//! Dashboard → Hub (V3 Phase 56.2): the library as its hub sees it now, asked live:
//! where it stands there (used, new, established), what it may do now and later, the
//! day's traffic with other libraries, the operator's message and what the operator did, with the reasons. What
//! is set is on Settings → Hub ([`super::hub_settings`]), which shows a suspension too.

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};

use super::figures::count;
use super::hub::call;
use super::{date, date_time, render};
use crate::annotations::now;
use crate::hub::LibraryLimits;
use crate::hub_client::store::{self, HubLibrary};
use crate::hub_client::{HubInfo, HubLending, HubUrl, LibraryState, LibraryUsage};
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
    /// Where the library stands: used, new, established (V3 Phase 56.11).
    pub(super) steps: Vec<Step>,
    /// What it stores and may do.
    pub(super) limits: Vec<LimitRow>,
    /// When the limits of a new library end: the date heads their column.
    pub(super) after: Option<String>,
    /// When the hub said all this.
    pub(super) as_of: String,
    /// Today's traffic with other libraries.
    pub(super) today: Vec<String>,
    /// Who runs the hub and its rules (V3 Phase 56.11.1).
    pub(super) about: Vec<AboutGroup>,
    /// Newest first.
    pub(super) notices: Vec<OperatorNoticeView>,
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

impl OnHubView {
    /// The heading of the column with the limits of a library no longer new.
    fn after_head(&self) -> Option<String> {
        self.after.as_ref().map(|date| format!("From {date}"))
    }

    /// Whether the hub shares books between libraries, if it could tell.
    pub(super) fn shares_books(&self) -> Option<bool> {
        self.lending
            .as_ref()
            .map(|l| l.as_ref().is_some_and(|l| l.outsiders))
    }
}

/// A step of the library's way on its hub (V3 Phase 56.11).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Step {
    title: &'static str,
    state: StepState,
    text: String,
    /// Whether it links to what makes the library used.
    links: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepState {
    Done,
    Current,
    Ahead,
}

impl StepState {
    fn mark(self) -> &'static str {
        match self {
            Self::Done => "✓",
            Self::Current => "●",
            Self::Ahead => "○",
        }
    }

    /// The mark in words, for those who do not see it.
    fn words(self) -> &'static str {
        match self {
            Self::Done => "Done:",
            Self::Current => "Now:",
            Self::Ahead => "Ahead:",
        }
    }
}

/// `9 days left` until `until`, the day begun included.
pub(super) fn days_left(until: i64) -> String {
    let days = (until - now()).max(0) as u64;
    format!("{} left", count(days.div_ceil(86_400), "day", "days"))
}

/// Where the library stands, by what the hub said: a step it says nothing of is left
/// out. `probation_days` is the hub's setting.
fn steps(hub: &LibraryState, probation_days: Option<u32>) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut step = |title, state, text: String| {
        steps.push(Step {
            title,
            state,
            text,
            links: title == "Used" && state == StepState::Current,
        });
    };
    match (hub.first_used, hub.unused_delete_at) {
        (Some(true), _) => step(
            "Used",
            StepState::Done,
            "Someone signed in on a device, or a book was sent.".to_owned(),
        ),
        (_, Some(at)) => step(
            "Used",
            StepState::Current,
            format!(
                "Nobody has used the library on the hub yet: it will be deleted on {} unless \
                 someone signs in on a device or a book is sent to a phone.",
                date(at)
            ),
        ),
        (Some(false), None) => step(
            "Used",
            StepState::Current,
            "Nobody has used the library on the hub yet.".to_owned(),
        ),
        (None, None) => {}
    }
    match hub.probation_until {
        Some(until) => step(
            "New library",
            StepState::Current,
            format!(
                "{}, until {}. Nothing to do: it ends by itself.",
                days_left(until),
                date(until)
            ),
        ),
        None if probation_days.is_some_and(|days| days > 0) => step(
            "New library",
            StepState::Done,
            "This time is over: the library has the hub's usual limits.".to_owned(),
        ),
        None => {}
    }
    let gives = "Should the library ever be deleted on the hub, its handle is not given to another \
                 library soon.";
    match hub.established {
        Some(true) => step("Established", StepState::Done, gives.to_owned()),
        Some(false) => {
            let when = match (hub.active_days, hub.established_active_days) {
                (Some(online), Some(needed)) if needed > 0 => format!(
                    "Once it was used, is no longer new and was online on {} ({} so far).",
                    count(u64::from(needed), "day", "days"),
                    online.min(needed)
                ),
                (_, Some(0)) => "Once it is used and no longer new.".to_owned(),
                _ => "Not yet.".to_owned(),
            };
            step("Established", StepState::Ahead, format!("{when} {gives}"));
        }
        None => {}
    }
    steps
}

/// A limit of the library on its hub.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LimitRow {
    pub(super) what: &'static str,
    /// What is used of it, where that is counted.
    pub(super) used: String,
    pub(super) now: String,
    /// The value for a library that is no longer new, when it is another one.
    pub(super) after: Option<String>,
}

/// The rows of the limits `now` and, for a new library, `after`.
pub(super) fn limit_rows(
    usage: Option<&LibraryUsage>,
    now: &LibraryLimits,
    after: Option<&LibraryLimits>,
) -> Vec<LimitRow> {
    let row = |what, used: Option<String>, value: &dyn Fn(&LibraryLimits) -> String| {
        let now = value(now);
        LimitRow {
            what,
            used: used.unwrap_or_default(),
            after: after.map(value).filter(|after| *after != now),
            now,
        }
    };
    let number = |max: u64| match max {
        0 => "No limit".to_owned(),
        max => max.to_string(),
    };
    let allowed = |yes: bool| if yes { "Allowed" } else { "Not allowed" }.to_owned();
    vec![
        row(
            "Storage",
            usage.map(|u| size(u.bytes)),
            &|l| match l.max_bytes {
                0 => number(0),
                max => size(max),
            },
        ),
        row("Books", usage.map(|u| u.publications.to_string()), &|l| {
            number(l.max_publications)
        }),
        row("Accounts", usage.map(|u| u.accounts.to_string()), &|l| {
            number(l.max_accounts)
        }),
        row("Invites of new people a day", None, &|l| {
            number(l.invites_per_day.into())
        }),
        row("Letters and requests to other libraries", None, &|l| {
            allowed(l.writes_out)
        }),
        row("Letters and requests from other libraries", None, &|l| {
            allowed(l.takes_requests)
        }),
    ]
}

/// The limits in the state of the library; of an older hub, which sends only its
/// quotas, the first three.
fn state_limits(hub: &LibraryState) -> Vec<LimitRow> {
    if let Some(limits) = &hub.limits {
        return limit_rows(Some(&hub.usage), limits, hub.limits_after.as_ref());
    }
    let quotas = LibraryLimits {
        max_bytes: hub.quotas.max_bytes,
        max_publications: hub.quotas.max_publications,
        max_accounts: hub.quotas.max_accounts,
        invites_per_day: 0,
        writes_out: false,
        takes_requests: false,
    };
    let mut rows = limit_rows(Some(&hub.usage), &quotas, None);
    rows.truncate(3);
    rows
}

/// Some of the hub's rules under one heading (V3 Phase 56.11.1).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AboutGroup {
    title: &'static str,
    rows: Vec<AboutRow>,
}

#[derive(Debug, PartialEq, Eq)]
struct AboutRow {
    what: &'static str,
    text: String,
    /// Where the text leads.
    link: Option<String>,
}

/// When the hub deletes a book nobody opens (`days` 0: never).
pub(super) fn unopened_book(days: u32) -> String {
    match days {
        0 => "Stays until it is removed".to_owned(),
        days => format!(
            "Deleted from the hub after {}; your library keeps its own",
            count(days.into(), "day", "days")
        ),
    }
}

/// Who runs the hub and by what rules, as its `/api/info` says; what it does not say is
/// left out, and so is what the library may store (its own quotas are in the limits).
fn about(info: &HubInfo, url: &HubUrl) -> Vec<AboutGroup> {
    let days = |n: u32| count(n.into(), "day", "days");
    let most = |n: u64| match n {
        0 => "No limit".to_owned(),
        n => format!("At most {n}"),
    };
    let row = |what, text: Option<String>| {
        text.filter(|text| !text.is_empty()).map(|text| AboutRow {
            what,
            text,
            link: None,
        })
    };
    let (operator, limits) = (info.operator.as_ref(), &info.limits);
    let (mail, lending) = (info.mail.as_ref(), info.lending.as_ref());
    let terms = operator.filter(|o| o.terms).map(|o| AboutRow {
        what: "Terms of use",
        text: match o.terms_version.as_str() {
            "" => "Read them".to_owned(),
            version => format!("Version {version}"),
        },
        link: Some(url.page("/terms")),
    });
    let sharing = lending.map(|l| {
        if !l.outsiders {
            return "This hub does not share books between libraries.".to_owned();
        }
        let mut text = "Allowed".to_owned();
        if let Some(n) = l.book_requests_per_day {
            text.push_str(&format!(
                "; a person may ask one library for {} a day",
                count(n.into(), "book", "books")
            ));
        }
        if let Some(n) = l.max_lent_copy_days {
            text.push_str(&format!("; a copy stays at most {}", days(n)));
        }
        text
    });
    let groups = [
        (
            "The hub",
            vec![
                row("Run by", operator.map(|o| o.name.clone())),
                row("Contact", operator.map(|o| o.contact.clone())),
                terms,
                row("Version", Some(format!("shelfgauge {}", info.version))),
                row(
                    "New books and marks",
                    info.accepting.map(|yes| {
                        if yes {
                            "Taken"
                        } else {
                            "Refused for now: the hub is full"
                        }
                        .to_owned()
                    }),
                ),
            ],
        ),
        (
            "How long things are kept",
            vec![
                row(
                    "A book nobody opens",
                    Some(unopened_book(limits.publication_expiry_days)),
                ),
                row(
                    "An account or a library nobody uses",
                    limits.expiry_days.map(|n| match n {
                        0 => "Stays".to_owned(),
                        n => format!("Deleted after {}", days(n)),
                    }),
                ),
                row(
                    "An account an admin deleted",
                    limits.deletion_delay_days.map(|n| match n {
                        0 => "Gone at once".to_owned(),
                        n => format!("Read only for {}, then gone", days(n)),
                    }),
                ),
                row(
                    "The name of a deleted person",
                    limits.name_reuse_days.map(|n| match n {
                        0 => "Never given to anyone else".to_owned(),
                        n => format!("Not given to anyone else for {}", days(n)),
                    }),
                ),
                row(
                    "An invite",
                    limits
                        .member_invite_max_days
                        .map(|n| format!("Valid for at most {}", days(n))),
                ),
            ],
        ),
        (
            "Each person",
            vec![
                row("Devices", info.quotas.and_then(|q| q.max_devices).map(most)),
                row(
                    "Letters a day",
                    mail.map(|m| most(m.letters_per_day.into())),
                ),
                row(
                    "New people to write to a day, in other libraries",
                    mail.and_then(|m| m.new_correspondents_per_day)
                        .map(|n| most(n.into())),
                ),
                row(
                    "People in a group",
                    mail.and_then(|m| m.group_members).map(|n| most(n.into())),
                ),
            ],
        ),
        (
            "Other libraries",
            vec![
                row(
                    "A request for the catalog",
                    lending.map(|l| format!("Waits {} for an answer", days(l.access_request_days))),
                ),
                row(
                    "A letter to the library",
                    mail.map(|m| format!("Can be answered for {}", days(m.library_reply_days))),
                ),
                row("Sharing books", sharing),
            ],
        ),
    ];
    groups
        .into_iter()
        .map(|(title, rows)| AboutGroup {
            title,
            rows: rows.into_iter().flatten().collect(),
        })
        .filter(|group| !group.rows.is_empty())
        .collect()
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
        "probation_ended" => {
            "The hub's operator ended the library's time as a new one: it has the hub's \
                              usual limits."
                .to_owned()
        }
        "probation_extended" => format!(
            "The hub's operator extended the library's time as a new one{}.",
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
        "unestablished" => "The hub's operator took the library's established status away: its \
             days online count from 0 again."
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
        "{} requests and letters received, {} answers sent, \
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
    Ok(OnHubView {
        error: None,
        hub_notice: info.notice.as_ref().map(|n| (n.text.clone(), date(n.at))),
        suspended: hub_state.suspended,
        steps: steps(&hub_state, info.limits.probation_days),
        limits: state_limits(&hub_state),
        after: (hub_state.limits_after.and(hub_state.probation_until)).map(date),
        as_of: date_time(now()),
        today: today_lines(&hub_state.today),
        about: about(&info, &library.hub_url),
        notices: (hub_state.notices.iter().rev())
            .map(|n| OperatorNoticeView {
                when: date_time(n.at),
                text: notice_text(n, &names),
                reason: n.reason.clone(),
            })
            .collect(),
        handle_held: hub_state.handle_held,
        held_names,
        lending: Some(info.lending.clone()),
        removed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: i64 = 86_400;

    /// The hub's answer with `more` in it; without it, as an older hub sends it.
    fn state(more: serde_json::Value) -> LibraryState {
        let mut answer = json!({
            "suspended": false,
            "usage": { "bytes": 1024, "publications": 3, "accounts": 2 },
            "quotas": { "max_bytes": 2048, "max_publications": 0, "max_accounts": 6 },
            "notices": [],
        });
        let fields = answer.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        serde_json::from_value(answer).unwrap()
    }

    fn limits(max_bytes: u64, max_accounts: u64, open: bool) -> serde_json::Value {
        json!({
            "max_bytes": max_bytes, "max_publications": 0, "max_accounts": max_accounts,
            "invites_per_day": 3, "writes_out": open, "takes_requests": open,
        })
    }

    fn said(steps: &[Step]) -> Vec<(&str, StepState)> {
        steps.iter().map(|s| (s.title, s.state)).collect()
    }

    #[test]
    fn nothing_is_guessed_about_an_older_hub() {
        let old = state(json!({}));
        assert_eq!(steps(&old, None), []);
        let rows = state_limits(&old);
        let shown: Vec<_> = (rows.iter())
            .map(|r| (r.what, &*r.used, &*r.now, r.after.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Storage", "1.0 KiB", "2.0 KiB", None),
                ("Books", "3", "No limit", None),
                ("Accounts", "2", "6", None),
            ]
        );
        // 0.28 says who is established, not the days online.
        let old = state(json!({ "first_used": true, "established": false }));
        let steps = steps(&old, None);
        assert_eq!(
            said(&steps),
            [("Used", StepState::Done), ("Established", StepState::Ahead)]
        );
        assert!(steps[1].text.starts_with("Not yet. "), "{steps:?}");
    }

    #[test]
    fn a_new_library_has_its_steps_and_both_limits() {
        let until = now() + 8 * DAY + 60;
        let new = state(json!({
            "first_used": false, "established": false, "unused_delete_at": now() + DAY,
            "probation_until": until, "active_days": 40, "established_active_days": 30,
            "limits": limits(2048, 6, false), "limits_after": limits(0, 6, true),
        }));
        let steps = steps(&new, Some(14));
        assert_eq!(
            said(&steps),
            [
                ("Used", StepState::Current),
                ("New library", StepState::Current),
                ("Established", StepState::Ahead)
            ]
        );
        assert!(steps[0].links && !steps[1].links);
        assert!(
            steps[1].text.starts_with("9 days left, until "),
            "{steps:?}"
        );
        assert!(
            steps[2].text.contains("on 30 days (30 so far)"),
            "{steps:?}"
        );
        let rows = state_limits(&new);
        assert_eq!(rows[0].after.as_deref(), Some("No limit"));
        assert_eq!(rows[2].after, None, "the same now and after: one value");
        assert_eq!(rows[4].now, "Not allowed");
        assert_eq!(rows[5].after.as_deref(), Some("Allowed"));
    }

    #[test]
    fn a_hub_with_every_setting_at_0_has_no_dates_and_no_days() {
        let zero = state(json!({
            "first_used": false, "established": false, "active_days": 4,
            "established_active_days": 0, "limits": limits(0, 6, true),
        }));
        let steps = steps(&zero, Some(0));
        assert_eq!(
            said(&steps),
            [
                ("Used", StepState::Current),
                ("Established", StepState::Ahead)
            ]
        );
        assert!(!steps[0].text.contains("deleted"), "{steps:?}");
        assert!(
            steps[1]
                .text
                .starts_with("Once it is used and no longer new."),
            "{steps:?}"
        );
        assert!(state_limits(&zero).iter().all(|r| r.after.is_none()));
    }

    fn info(more: serde_json::Value) -> HubInfo {
        let mut answer = json!({
            "service": "shelfgauge-hub", "version": "0.28.0", "registration": "open",
            "formats": { "min": 2, "max": 2 },
            "limits": {
                "max_blob_bytes": 1, "max_record_bytes": 1, "max_sync_records": 1,
                "publication_expiry_days": 0,
            },
        });
        let fields = answer.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        serde_json::from_value(answer).unwrap()
    }

    #[test]
    fn a_hub_that_says_little_has_few_rules() {
        let url = HubUrl::parse("https://hub.example.org").unwrap();
        let groups = about(&info(json!({})), &url);
        let shown: Vec<_> = (groups.iter())
            .flat_map(|g| g.rows.iter().map(|r| (g.title, r.what, &*r.text)))
            .collect();
        assert_eq!(
            shown,
            [
                ("The hub", "Version", "shelfgauge 0.28.0"),
                (
                    "How long things are kept",
                    "A book nobody opens",
                    "Stays until it is removed"
                ),
            ]
        );
    }

    #[test]
    fn a_0_is_said_in_words() {
        let url = HubUrl::parse("https://hub.example.org").unwrap();
        let zero = info(json!({
            "accepting": false,
            "operator": { "name": "", "contact": "", "terms": true },
            "limits": {
                "max_blob_bytes": 1, "max_record_bytes": 1, "max_sync_records": 1,
                "publication_expiry_days": 1, "expiry_days": 0, "deletion_delay_days": 0,
                "name_reuse_days": 0,
            },
            "quotas": { "max_bytes": 5, "max_devices": 0 },
            "mail": { "max_letter_bytes": 1024, "letters_per_day": 0, "library_reply_days": 1 },
            "lending": {
                "access_request_days": 1, "max_record_bytes": 1, "outsiders": true,
                "book_requests_per_day": 1, "max_lent_copy_days": 3,
            },
        }));
        let groups = about(&zero, &url);
        let rows: Vec<_> = groups.iter().flat_map(|g| &g.rows).collect();
        let text = |what| rows.iter().find(|r| r.what == what).map(|r| &*r.text);
        assert_eq!(text("Run by"), None, "an empty name is not said");
        assert_eq!(text("Terms of use"), Some("Read them"));
        assert_eq!(
            text("New books and marks"),
            Some("Refused for now: the hub is full")
        );
        assert_eq!(
            text("A book nobody opens"),
            Some("Deleted from the hub after 1 day; your library keeps its own")
        );
        assert_eq!(text("An account or a library nobody uses"), Some("Stays"));
        assert_eq!(text("An account an admin deleted"), Some("Gone at once"));
        assert_eq!(
            text("The name of a deleted person"),
            Some("Never given to anyone else")
        );
        assert_eq!(text("Devices"), Some("No limit"));
        assert_eq!(text("Letters a day"), Some("No limit"));
        assert_eq!(text("People in a group"), None);
        assert_eq!(
            text("Sharing books"),
            Some(
                "Allowed; a person may ask one library for 1 book a day; a copy stays at most \
                 3 days"
            )
        );
    }

    #[test]
    fn a_library_no_longer_new_is_told_so() {
        let over = state(json!({ "first_used": true, "established": true }));
        let steps = steps(&over, Some(14));
        assert!(
            steps.iter().all(|s| s.state == StepState::Done),
            "{steps:?}"
        );
        assert_eq!(steps.len(), 3);
    }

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
