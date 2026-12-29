//! shelfgauge command-line entry point.

mod cli;

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use shelfgauge::annotations::attach;
use shelfgauge::annotations::export::Exporter;
use shelfgauge::annotations::store::UserData;
use shelfgauge::config::{AuthMode, Config, ConfigOverrides, LiveConfig};
use shelfgauge::container::ReadLimits;
use shelfgauge::format::PARSER_STACK_SIZE;
use shelfgauge::library::Library;
use shelfgauge::profiles::{Profile, Role, password, session, store as profile_store};
use shelfgauge::scanner::{BackgroundScan, ScanPhase, ScanProgress, Scanner};
use shelfgauge::web;

use cli::{
    AccountCommand, Cli, DenyCommand, HubAction, MailCommand, Mode, PeersCommand, ProbationCommand,
    ProfilesAction, RecoveryAction, RegistrationCommand, StateCommand,
};

/// The allocator of the static Linux build (musl's own is slow under many threads).
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Read connections for the web handlers.
const READ_POOL_SIZE: u32 = 4;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    cli::init_logging(cli.log_level(), cli.log_format.into());
    let invocation = cli.invocation();
    if let Mode::Hub(action) = invocation.mode {
        return hub(&invocation.path, invocation.explicit_path, action);
    }
    if let Mode::CheckCopy(file) = &invocation.mode {
        return check_copy(file);
    }

    let library = if invocation.explicit_path {
        Library::open(&invocation.path)?
    } else {
        // Without an explicit PATH, never turn the current directory into a library.
        Library::open_existing(&invocation.path).map_err(|e| match e {
            shelfgauge::Error::NotALibrary(_) => anyhow::anyhow!(
                "{e}\nTo create a library here, run `shelfgauge .` or `shelfgauge scan .`; \
                 or pass the path of an existing library."
            ),
            e => e.into(),
        })?
    };
    let config_path = library.config_path();
    let loaded = Config::load_or_create(&config_path)?;
    if loaded.created {
        tracing::info!(config = ?config_path, "created the default config");
    }
    for key in &loaded.unknown_keys {
        tracing::warn!(key = ?key, config = ?config_path, "unknown config key is ignored");
    }
    let mut config = loaded.config;
    config.apply_overrides(&invocation.overrides)?;
    // Debug-escaped: one log line, not one per config line.
    tracing::debug!(
        config = ?config_path,
        values = ?config.to_toml().trim_end(),
        "effective config"
    );

    match invocation.mode {
        Mode::Scan => scan(&library, &config),
        Mode::Serve { scan } => serve(library, &config, &invocation.overrides, scan),
        Mode::ExportAnnotations { profile } => {
            export_annotations(&library, &config, profile.as_deref())
        }
        Mode::Profiles(action) => profiles(&library, &config, action),
        Mode::Recovery(action) => recovery(&library, action),
        Mode::Errors => errors(&library),
        Mode::Copy { to } => copy(&library, to),
        Mode::Hub(_) | Mode::CheckCopy(_) => unreachable!("handled before the library is opened"),
    }
}

/// `shelfgauge hub …`: serves or manages the hub in `data` (created only if
/// `explicit`, when serving).
fn hub(data: &std::path::Path, explicit: bool, action: HubAction) -> anyhow::Result<()> {
    use shelfgauge::hub::{self, Hub, HubState};

    match &action {
        HubAction::Check { url: Some(url) } => return check_hub(url),
        HubAction::Check { url: None } => return check_hub_config(data),
        HubAction::Reload => return reload_hub(data),
        _ => {}
    }

    let create = explicit && action == HubAction::Serve;
    // Before the hub is opened, which finds the machine's limits with it (Phase A):
    // every held call is an open connection. Every command raises it, so `hub limits`
    // shows what a hub started here gets.
    let raised = hub::machine::raise_open_files();
    let opened = Hub::open(data, create)?;
    let config_path = data.join(hub::CONFIG_FILE);
    if opened.created {
        tracing::info!(config = ?config_path, "created a new hub");
    }
    let hub = opened.hub;
    // A second hub on the same data is refused.
    let pid_lock = if action == HubAction::Serve {
        Some(hub::PidLock::acquire(data).map_err(|e| match e {
            hub::HubError::AlreadyServing => anyhow::anyhow!(
                "another hub serves {} already (stop it first, or use `shelfgauge hub reload`)",
                data.display()
            ),
            e => e.into(),
        })?)
    } else {
        None
    };
    let now = shelfgauge::annotations::now();
    match action {
        HubAction::Serve => {
            let config = hub.config();
            let open_files = match raised {
                Some(Ok((before, after))) => {
                    tracing::info!(
                        soft = after.soft,
                        hard = after.hard,
                        was = before.soft,
                        "open files: soft {}, hard {}",
                        after.soft,
                        after.hard
                    );
                    Some(after)
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "cannot raise the open-files limit");
                    hub::machine::open_files()
                }
                None => None,
            };
            let listener = hub::bind(&config)?;
            hub::log_start_hints(&config);
            let open_files_warning = open_files.and_then(|files| {
                hub::machine::open_files_warning(files.soft, config.max_held_calls())
            });
            for warning in config.warnings().into_iter().chain(open_files_warning) {
                tracing::warn!("{warning}");
            }
            tracing::info!(values = %config.log_line(), "hub settings in force");
            tracing::info!(values = %config.machine_line(), "machine limits in force");
            let _pid_lock = pid_lock;
            if let Some(files) = open_files {
                hub.set_open_files(files);
            }
            let state = HubState::new(hub);
            let url = state.display_url();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("cannot start the async runtime")?;
            runtime.block_on(async {
                let shutdown = shutdown_signal().context("cannot listen for Ctrl+C")?;
                println!("Hub serving {url}  (Ctrl+C to stop)");
                hub::serve(listener, state, shutdown)
                    .await
                    .context("the hub server failed")
            })?;
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
        HubAction::Takedown { id, reason } => {
            let reason = reason_text(&reason)?;
            let id: shelfgauge::publication::format::PublicationId = id
                .trim()
                .to_ascii_lowercase()
                .parse()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let library = hub.takedown_by_operator(&id, &reason, now)?;
            if library.is_some() {
                println!("Took the publication down; its id is refused from now on.");
            } else {
                println!("There is no such publication; its id is refused from now on.");
            }
        }
        HubAction::Libraries => {
            let libraries = hub.libraries()?;
            let config = hub.config();
            let days = hub.library_days(now)?;
            for l in &libraries {
                let today = days.get(&l.id).cloned().unwrap_or_default();
                println!("{}{}", library_line(l, &config, now), today_text(&today));
            }
            match libraries.len() {
                1 => println!("1 library."),
                n => println!("{n} libraries."),
            }
        }
        HubAction::Library {
            library,
            change:
                Some(change @ (StateCommand::Establish { .. } | StateCommand::Unestablish { .. })),
        } => {
            let (establish, reason) = match change {
                StateCommand::Establish { reason } => (true, reason),
                StateCommand::Unestablish { reason } => (false, reason),
                _ => unreachable!("matched above"),
            };
            let reason = reason_text(&reason)?;
            match hub.set_established(library, establish, &reason, now)? {
                None => {
                    anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)")
                }
                Some(false) if establish => println!("Library {library} is established already."),
                Some(false) => println!("Library {library} is not established."),
                Some(true) if establish => println!(
                    "Library {library} is established now: it can no longer change its handle, \
                     and its deletion retires it. Its admin is told the reason."
                ),
                Some(true) => println!(
                    "Library {library} is no longer established; it counts its days online \
                     from 0 again."
                ),
            }
        }
        HubAction::Library {
            library,
            change: Some(StateCommand::ResetKeys { reason }),
        } => {
            let reason = reason_text(&reason)?;
            match hub.reset_library_keys(library, &reason, now)? {
                None => {
                    anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)")
                }
                Some(false) => println!("Library {library} has published no keys."),
                Some(true) => println!(
                    "Removed the keys and the card of library {library}: it publishes new ones                      at its next contact; readers who pinned the old keys are warned. Its                      admin is told the reason."
                ),
            }
        }
        HubAction::Library {
            library,
            change: Some(change),
        } => {
            let (suspend, reason) = match change {
                StateCommand::Suspend { reason } => (true, reason),
                StateCommand::Resume { reason } => (false, reason),
                _ => unreachable!("matched above"),
            };
            let reason = reason_text(&reason)?;
            match hub.set_library_suspended(library, suspend, &reason, now)? {
                None => {
                    anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)")
                }
                Some(false) => println!(
                    "Library {library} is {} already.",
                    if suspend {
                        "suspended"
                    } else {
                        "not suspended"
                    }
                ),
                Some(true) if suspend => println!(
                    "Suspended library {library}: it and its accounts can only read and \
                     export now; its admin is told the reason."
                ),
                Some(true) => println!("Library {library} is active again."),
            }
        }
        HubAction::Account { address, change } => {
            let (name, handle) = hub::address::parse_sign_in(&address).ok_or_else(|| {
                anyhow::anyhow!("{address:?} is not an address of this hub (name.library)")
            })?;
            let Some(account) = hub.account(&name, &handle)? else {
                anyhow::bail!("there is no account {name}.{handle} on this hub");
            };
            match change {
                None => println!(
                    "Account {name}.{handle}: internal number {}, library {}, {}, {}",
                    account.id,
                    account.library,
                    account.role.as_str(),
                    account.state
                ),
                Some(AccountCommand::Suspend { .. } | AccountCommand::Resume { .. })
                    if account.role == hub::Role::Owner =>
                {
                    anyhow::bail!(
                        "{name}.{handle} is the library's own account: use `shelfgauge hub \
                         library {} suspend` (or `resume`)",
                        account.library
                    );
                }
                Some(AccountCommand::Suspend { reason }) => {
                    let reason = reason_text(&reason)?;
                    if hub.set_account_suspended(&account, true, &reason, now)? {
                        println!(
                            "Suspended {name}.{handle}: it can only read and export now; \
                             its library's admin is told the reason."
                        );
                    } else {
                        println!("{name}.{handle} is suspended already.");
                    }
                }
                Some(AccountCommand::Resume { reason }) => {
                    let reason = reason_text(&reason)?;
                    if hub.set_account_suspended(&account, false, &reason, now)? {
                        println!("{name}.{handle} is active again.");
                    } else {
                        println!("{name}.{handle} is not suspended.");
                    }
                }
                Some(AccountCommand::Delete {
                    reason,
                    now: at_once,
                }) => {
                    let reason = reason_text(&reason)?;
                    hub.delete_account_by_operator(&account, &reason, at_once, now)?;
                    println!("Deleted {name}.{handle} with its devices and reading data.");
                }
            }
        }
        HubAction::Notice { text, clear } => {
            if clear {
                hub.set_hub_notice(None, now)?;
                println!("The hub's notice is removed (readers see it go within a minute).");
            } else if let Some(text) = text {
                let text = reason_text(&text)?;
                hub.set_hub_notice(Some(&text), now)?;
                println!("The hub's notice is set (readers see it within a minute).");
            } else {
                match hub.hub_notice()? {
                    Some((text, at)) => println!("{} (set {})", text, unix_time_text(at)),
                    None => println!("The hub has no notice."),
                }
            }
        }
        HubAction::Library {
            library,
            change: None,
        } => {
            let Some(l) = hub.library(library)? else {
                anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)");
            };
            let config = hub.config();
            let (quotas, max_accounts) = l.limits(&config, now);
            println!("Library {}", l.id);
            println!("  state          {}", l.state);
            println!("  created        {} days ago", days_ago(l.created_at, now));
            println!(
                "  last activity  {} days ago",
                days_ago(l.last_seen_at, now)
            );
            println!(
                "  accounts       {} of {} (the library's own included)",
                l.usage.accounts, max_accounts
            );
            println!("  devices        {}", l.usage.devices);
            let standing = &l.standing;
            let libraries = &config.libraries;
            println!(
                "  probation      {}",
                if libraries.probation_days == 0 {
                    "none on this hub".to_owned()
                } else if standing.in_probation(now) {
                    format!("until {}", unix_time_text(standing.probation_end))
                } else {
                    format!("ended {}", unix_time_text(standing.probation_end))
                }
            );
            println!(
                "  first use      {}",
                match (
                    standing.first_used_at,
                    standing.unused_delete_at(libraries.unused_library_days)
                ) {
                    (Some(at), _) => unix_time_text(at),
                    (None, Some(at)) =>
                        format!("none yet (deleted {} unless used)", unix_time_text(at)),
                    (None, None) => "none yet".to_owned(),
                }
            );
            println!(
                "  established    {}",
                match standing.established_at {
                    Some(at) => format!("since {}", unix_time_text(at)),
                    None => format!(
                        "not yet ({} of {} days online)",
                        standing.active_days, libraries.established_active_days
                    ),
                }
            );
            if let Some(network) = &standing.reg_network {
                println!("  registered     from {network} (kept during probation)");
            }
            println!(
                "  publications   {}{}",
                l.usage.publications,
                match quotas.max_publications {
                    0 => String::new(),
                    n => format!(" of {n}"),
                }
            );
            println!("  records        {}", l.usage.records);
            println!(
                "  stored         {}",
                usage_text(l.usage.bytes, quotas.max_bytes)
            );
            println!(
                "  quotas         {} ({})",
                quota_text(&quotas),
                match (l.quotas.is_empty(), l.standing.in_probation(now)) {
                    (true, false) => "the hub's",
                    (false, false) => "own",
                    (true, true) => "the hub's, in probation",
                    (false, true) => "own, in probation",
                }
            );
            let today = hub.library_days(now)?.remove(&library).unwrap_or_default();
            let mailbox = hub.mailboxes()?.remove(&library).unwrap_or_default();
            println!(
                "  mailbox        {} records, {} bytes (of {})",
                mailbox.records, mailbox.bytes, config.lending.max_mailbox_bytes
            );
            println!(
                "  granted        {} people read its catalog",
                hub.read_token_count(library)?
            );
            println!("  today          {}", day_text(&today));
            println!(
                "  refused today  by the library: {}; by its people's devices: {}",
                refusals_text(&today.refused),
                refusals_text(&today.members_refused)
            );
            let entries = hub.log_entries(Some(library), 20)?;
            if entries.is_empty() {
                println!("  The operator log has nothing about it.");
            } else {
                println!("  Operator log (newest first):");
                for e in &entries {
                    println!("    {}", log_line(e));
                }
            }
        }
        HubAction::Status { json } => {
            let report = hub::status_report(&hub, data, now)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_status(&report, &hub.config());
            }
        }
        HubAction::Log { library, limit } => {
            let entries = hub.log_entries(library, limit)?;
            for e in entries.iter().rev() {
                println!("{}", log_line(e));
            }
            if entries.is_empty() {
                println!("The operator log is empty.");
            }
        }
        HubAction::Check { .. } | HubAction::Reload => {
            unreachable!("handled before the hub is opened")
        }
        HubAction::Limits => print_limits(&hub, &config_path)?,
        HubAction::DeleteLibrary {
            library,
            reason,
            now: at_once,
        } => {
            let reason = reason_text(&reason)?;
            if hub.delete_library_by_operator(library, &reason, at_once, now)? {
                println!(
                    "Deleted library {library} with its accounts, devices, books and reading \
                     data."
                );
            } else {
                anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)");
            }
        }
        HubAction::Quota {
            library,
            max_bytes,
            max_publications,
            reason,
        } => {
            let Some(mut own) = hub.library_quotas(library)? else {
                anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)");
            };
            let changes = [
                (&mut own.max_bytes, max_bytes),
                (&mut own.max_publications, max_publications),
            ];
            let mut changed = false;
            for (field, value) in changes {
                if let Some(value) = value {
                    *field = value.own();
                    changed = true;
                }
            }
            if changed {
                let Some(reason) = reason else {
                    anyhow::bail!(
                        "a quota change needs `--reason <text>`: the library's admin is told it"
                    );
                };
                let reason = reason_text(&reason)?;
                hub.set_library_quotas_by_operator(library, &own, &reason, now)?;
            }
            let defaults = &hub.config().quotas;
            println!(
                "Library {library}: {} ({})",
                quota_text(&own.over(defaults)),
                if own.is_empty() {
                    "the hub's quotas"
                } else {
                    "own quotas over the hub's"
                }
            );
        }
        HubAction::Registration { change } => hub_registration(&hub, data, change, now)?,
        HubAction::Mail { change: None } => {
            match hub.mail_paused_until(now)? {
                Some(until) => println!("Mail is paused until {}.", unix_time_text(until)),
                None => println!("Mail is not paused."),
            }
            let today = hub.status_today(now)?;
            println!("Today: {}.", day_text(&today));
        }
        HubAction::Mail {
            change: Some(MailCommand::Pause { duration, reason }),
        } => {
            let reason = reason_text(&reason)?;
            hub.set_mail_pause(Some(now + duration), &reason, now)?;
            println!(
                "Mail pauses until {}: letters (also within a library), access and book \
                 requests and libraries' answers are refused with a time to try again; \
                 catalogs and shared books can still be read.",
                unix_time_text(now + duration)
            );
        }
        HubAction::Mail {
            change: Some(MailCommand::Resume { reason }),
        } => {
            let reason = reason_text(&reason)?;
            hub.set_mail_pause(None, &reason, now)?;
            println!("Mail is no longer paused.");
        }
        HubAction::Deny { change: None } => {
            let list = hub.denied_networks()?;
            for network in &list {
                println!("{network}");
            }
            match list.len() {
                0 => println!("No network is denied."),
                1 => println!("1 network denied."),
                n => println!("{n} networks denied."),
            }
        }
        HubAction::Deny {
            change: Some(change),
        } => {
            let (text, deny, reason) = match change {
                DenyCommand::Add { network, reason } => (network, true, reason),
                DenyCommand::Remove { network, reason } => (network, false, reason),
            };
            let reason = reason_text(&reason)?;
            let Some(network) = hub::registration::deny_entry(&text) else {
                anyhow::bail!("{text:?} is not an address or a CIDR range (e.g. 192.0.2.0/24)");
            };
            let changed = hub.set_denied(&network, deny, &reason, now)?;
            match (deny, changed) {
                (true, true) => println!("No library is registered from {network} from now on."),
                (true, false) => println!("{network} is denied already."),
                (false, true) => println!("{network} may register libraries again."),
                (false, false) => println!("{network} is not on the deny list."),
            }
        }
        HubAction::Peers { change: None } => {
            match hub.config().network_name() {
                Some(name) => println!(
                    "This hub is {name}, its key {}.",
                    key_text(&hub.network_public()?)
                ),
                None => println!("This hub exchanges nothing with other hubs (`[network]`)."),
            }
            for p in hub.peers()? {
                println!(
                    "{}  {}  key {}  sent {}, accepted {}{}{}",
                    p.name,
                    p.rule.map_or("no rule", |rule| rule.as_str()),
                    p.public.map_or("none".to_owned(), |key| key_text(&key)),
                    p.sent,
                    p.received,
                    p.last_at
                        .map(|at| format!(", last {}", unix_time_text(at)))
                        .unwrap_or_default(),
                    p.changed_at
                        .map(|at| format!(
                            "  STOPPED: publishes the key {} since {}",
                            p.seen.map_or("?".to_owned(), |key| key_text(&key)),
                            unix_time_text(at)
                        ))
                        .unwrap_or_default(),
                );
            }
        }
        HubAction::Peers {
            change: Some(change),
        } => {
            use hub::network::Rule;
            let (text, rule, reason) = match change {
                PeersCommand::Allow { hub, reason } => (hub, Some(Rule::Allow), reason),
                PeersCommand::Deny { hub, reason } => (hub, Some(Rule::Deny), reason),
                PeersCommand::ForgetKey { hub, reason } => (hub, None, reason),
            };
            let reason = reason_text(&reason)?;
            let Some(name) = hub::network::hub_name(&text) else {
                anyhow::bail!("{text:?} is not a hub's name (e.g. hub.example.org)");
            };
            match rule {
                Some(rule) => {
                    let changed = hub.set_peer_rule(&name, rule, &reason, now)?;
                    match (rule, changed) {
                        (Rule::Allow, true) => println!("This hub exchanges with {name}."),
                        (Rule::Allow, false) => println!("{name} is allowed already."),
                        (Rule::Deny, true) => println!("This hub exchanges nothing with {name}."),
                        (Rule::Deny, false) => println!("{name} is denied already."),
                    }
                }
                None if hub.forget_peer_key(&name, &reason, now)? => println!(
                    "The key of {name} is forgotten: the next contact pins the one it publishes."
                ),
                None => println!("No key of {name} is pinned."),
            }
        }
        HubAction::Probation { library, change } => {
            let (days, reason) = match change {
                ProbationCommand::End { reason } => (None, reason),
                ProbationCommand::Extend { days, reason } => (Some(days), reason),
            };
            let reason = reason_text(&reason)?;
            let Some(end) = hub.set_probation(library, days, &reason, now)? else {
                anyhow::bail!("there is no library {library} (see `shelfgauge hub libraries`)");
            };
            if days.is_some() {
                println!(
                    "Library {library} is in probation until {}; its admin is told the reason.",
                    unix_time_text(end)
                );
            } else {
                println!("Library {library}'s probation ended; its admin is told the reason.");
            }
        }
        HubAction::Invite => {
            let (code, _) = hub.invite(now)?;
            hub.log_action(
                &hub::operator::Action {
                    action: "invite",
                    ..Default::default()
                },
                now,
            )?;
            println!("{}", code.as_str());
            eprintln!(
                "A one-time invite code, valid for {} days: enter it when creating a \
                 library on this hub.",
                hub.config().libraries.invite_days
            );
        }
    }
    Ok(())
}

/// `shelfgauge hub registration …`: shows the registration rule and its recent
/// numbers, or changes it (hub.toml and a reload of the serving hub) or pauses it.
fn hub_registration(
    hub: &shelfgauge::hub::Hub,
    data: &std::path::Path,
    change: Option<RegistrationCommand>,
    now: i64,
) -> anyhow::Result<()> {
    use shelfgauge::hub::config::Registration;
    let mode = match change {
        None => {
            let config = hub.config();
            let libraries = &config.libraries;
            let counts = hub.counts(now)?;
            println!("Registration: {}", libraries.registration.as_str());
            if let Some(until) = hub.registration_paused_until(now)? {
                println!("Paused by the operator until {}", unix_time_text(until));
            }
            println!(
                "Proof of work: {} bits per puzzle on a quiet hub  pace: {}",
                libraries.registration_pow,
                match libraries.new_libraries_per_hour {
                    0 => "no limit".to_owned(),
                    n => format!("{n} new libraries an hour"),
                }
            );
            println!(
                "New libraries: {} in the last hour, {} in 24 h  in probation: {}  \
                 established: {}",
                counts.registrations_hour,
                counts.new_libraries_day,
                counts.in_probation,
                counts.established
            );
            return Ok(());
        }
        Some(RegistrationCommand::Pause { duration, reason }) => {
            let reason = reason_text(&reason)?;
            hub.set_registration_pause(Some(now + duration), &reason, now)?;
            println!(
                "Registration pauses until {}: new libraries are refused with a time to \
                 try again.",
                unix_time_text(now + duration)
            );
            return Ok(());
        }
        Some(RegistrationCommand::Resume { reason }) => {
            let reason = reason_text(&reason)?;
            hub.set_registration_pause(None, &reason, now)?;
            println!("Registration is no longer paused.");
            return Ok(());
        }
        Some(RegistrationCommand::Open { reason }) => (Registration::Open, reason),
        Some(RegistrationCommand::Invite { reason }) => (Registration::Invite, reason),
        Some(RegistrationCommand::Closed { reason }) => (Registration::Closed, reason),
    };
    let (mode, reason) = mode;
    let reason = reason_text(&reason)?;
    hub.set_registration(mode, &reason, now)?;
    println!(
        "{} says registration = {:?} now.",
        data.join(shelfgauge::hub::CONFIG_FILE).display(),
        mode.as_str()
    );
    match shelfgauge::hub::PidLock::serving(data)? {
        Some(pid) => {
            send_hangup(pid)?;
            println!("Asked the hub (process {pid}) to reload it.");
        }
        None => println!("No hub serves this data directory now; its next start reads it."),
    }
    Ok(())
}

/// `shelfgauge hub check` without a URL: checks the hub.toml in `data`.
fn check_hub_config(data: &std::path::Path) -> anyhow::Result<()> {
    let (config, mut warnings) = shelfgauge::hub::check_config(data)?;
    // The hub raises its soft limit to the hard one at start: the hard limit here is
    // what a hub started from this shell gets (a systemd unit sets its own).
    warnings.extend(shelfgauge::hub::machine::open_files().and_then(|files| {
        shelfgauge::hub::machine::open_files_warning(files.hard, config.max_held_calls())
    }));
    for warning in &warnings {
        println!("warning: {warning}");
    }
    for note in config.suggestions() {
        println!("note: {note}");
    }
    println!(
        "Machine limits for a hub started here: {}",
        config.machine_line()
    );
    let path = data.join(shelfgauge::hub::CONFIG_FILE);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    println!(
        "{} is valid: {} settings, {} of them set in the file{}.",
        path.display(),
        config.settings().len(),
        shelfgauge::hub::config::keys_in(&text).len(),
        match warnings.len() {
            0 => String::new(),
            1 => ", 1 warning".to_owned(),
            n => format!(", {n} warnings"),
        }
    );
    Ok(())
}

/// `shelfgauge hub reload`: checks the hub.toml in `data` and sends SIGHUP to the hub
/// serving it.
fn reload_hub(data: &std::path::Path) -> anyhow::Result<()> {
    use shelfgauge::hub::{CONFIG_FILE, Hub, LOCK_FILE, PidLock, operator};
    // The file first: an invalid one would be refused by the hub anyway.
    let hub = Hub::open(data, false)?.hub;
    let Some(pid) = PidLock::serving(data)? else {
        anyhow::bail!(
            "no hub serves {} now ({LOCK_FILE} is not held); the next start reads {CONFIG_FILE}",
            data.display()
        );
    };
    send_hangup(pid)?;
    let action = operator::Action {
        action: "reload",
        ..Default::default()
    };
    hub.log_action(&action, shelfgauge::annotations::now())?;
    println!(
        "Asked the hub (process {pid}) to reload {CONFIG_FILE}; its log tells what changed \
         and which keys need a restart."
    );
    Ok(())
}

/// Sends SIGHUP to the process `pid` (with `kill`, so no unsafe code).
#[cfg(unix)]
fn send_hangup(pid: u32) -> anyhow::Result<()> {
    let status = std::process::Command::new("kill")
        .args(["-HUP", &pid.to_string()])
        .status()
        .context("cannot run `kill`")?;
    anyhow::ensure!(
        status.success(),
        "`kill -HUP {pid}` failed (run it as the hub's user, or `systemctl reload` its unit)"
    );
    Ok(())
}

/// A hub on Windows reloads only by a restart.
#[cfg(not(unix))]
fn send_hangup(_pid: u32) -> anyhow::Result<()> {
    anyhow::bail!("`hub reload` needs a Unix system; restart the hub to read hub.toml again")
}

/// `shelfgauge hub limits`: every setting with its source, the protocol's fixed
/// limits, the libraries' own quotas.
fn print_limits(hub: &shelfgauge::hub::Hub, config_path: &std::path::Path) -> anyhow::Result<()> {
    use shelfgauge::hub::config::{RESTART_ONLY, keys_in};
    let config = hub.config();
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("cannot read {}", config_path.display()))?;
    let set = keys_in(&text);
    let settings = config.settings();
    let width = settings.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    println!("Settings ({}):", config_path.display());
    for (key, value) in &settings {
        let source = if set.contains(key) {
            "hub.toml"
        } else {
            "default"
        };
        let restart = if RESTART_ONLY.contains(&key.as_str()) {
            "  (restart to change)"
        } else {
            ""
        };
        println!("  {key:<width$}  {value:<12}  {source}{restart}");
    }
    println!(
        "Machine limits in force for a hub started here (\"auto\" found on this machine; \
         `shelfgauge hub status` shows the serving hub's own):"
    );
    for (key, value, source) in config.machine_limits() {
        println!("  {key:<width$}  {value:<12}  {source}");
    }
    println!("Fixed by the protocol (published in /api/info):");
    for (key, value) in shelfgauge::hub::fixed_limits() {
        println!("  {key:<width$}  {value}");
    }
    let own: Vec<_> = (hub.libraries()?.into_iter())
        .filter(|l| !l.quotas.is_empty())
        .collect();
    if own.is_empty() {
        println!("No library has quotas of its own.");
    } else {
        println!("Libraries with quotas of their own (over [quotas]):");
        for l in own {
            println!(
                "  {:>5}  {}",
                l.id,
                quota_text(&l.quotas.over(&config.quotas))
            );
        }
    }
    Ok(())
}

/// `shelfgauge hub check <url>`: prints whether the hub serves this build's reader app;
/// an error when it does not.
fn check_hub(url: &str) -> anyhow::Result<()> {
    let url = shelfgauge::hub_client::HubUrl::parse(url)
        .map_err(|e| anyhow::anyhow!("the hub URL {e}"))?;
    let report = shelfgauge::hub::check::check(&url).map_err(|e| anyhow::anyhow!("{e}"))?;
    let version = shelfgauge::VERSION;
    println!(
        "The hub at {url} runs shelfgauge {}; this is {version}.",
        report.hub_version
    );
    match &report.network {
        Some(name) => println!("It exchanges with other hubs as {name}."),
        None => println!("It exchanges nothing with other hubs (`[network]` in hub.toml)."),
    }
    for path in &report.differing {
        println!("  differs: {path}");
    }
    for (path, status) in &report.missing {
        println!("  not served (HTTP {status}): {path}");
    }
    if !report.csp_matches {
        println!("  the start page's Content-Security-Policy differs");
    }
    if report.matches() {
        println!(
            "All {} files of the reader app match this build (app version {}).",
            report.checked, report.app_version
        );
        return Ok(());
    }
    if !report.same_version() {
        anyhow::bail!(
            "the reader app differs; the hub runs another version, so check again with \
             shelfgauge {}",
            report.hub_version
        );
    }
    anyhow::bail!("the hub serves a reader app that differs from shelfgauge {version}")
}

/// The reason of an operator action, checked.
fn reason_text(text: &str) -> anyhow::Result<String> {
    let reason = shelfgauge::hub::operator::check_reason(text).map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(!reason.is_empty(), "the reason is empty");
    Ok(reason)
}

/// Whole days from `at` to `now`.
fn days_ago(at: i64, now: i64) -> i64 {
    (now - at).max(0) / 86_400
}

/// A byte count as `12.3 MiB`.
fn size_text(bytes: u64) -> String {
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

/// Stored bytes against a quota: `120.0 MiB of 1.0 GiB (12 %)`.
fn usage_text(bytes: u64, max: u64) -> String {
    match max {
        0 => size_text(bytes),
        max => format!(
            "{} of {} ({:.0} %)",
            size_text(bytes),
            size_text(max),
            bytes as f64 * 100.0 / max as f64
        ),
    }
}

/// One line of `hub libraries`.
fn library_line(
    l: &shelfgauge::hub::LibrarySummary,
    config: &shelfgauge::hub::config::HubConfig,
    now: i64,
) -> String {
    let (quotas, max_accounts) = l.limits(config, now);
    let own = if l.quotas.is_empty() {
        ""
    } else {
        "  own quotas"
    };
    format!(
        "{:>5}  {:<9}  created {} d ago  active {} d ago  {}/{} accounts  {} devices  \
         {} publications  {}{own}{}",
        l.id,
        l.state,
        days_ago(l.created_at, now),
        days_ago(l.last_seen_at, now),
        l.usage.accounts,
        max_accounts,
        l.usage.devices,
        l.usage.publications,
        usage_text(l.usage.bytes, quotas.max_bytes),
        standing_text(&l.standing, now),
    )
}

/// The day's counts of a library, or of the whole hub, for the operator.
fn day_text(today: &shelfgauge::hub::operator::LibraryDay) -> String {
    format!(
        "{} access requests sent, {} records into mailboxes, {} answers, {} catalog reads, \
         {} copies shared, {} reads of them, {} letters by people, {} library replies, {} \
         automatic letters",
        today.requests_sent,
        today.mailbox_received,
        today.replies,
        today.audience_reads,
        today.copies_shared,
        today.shared_reads,
        today.letters_sent,
        today.letters_replied,
        today.letters_automatic
    )
}

/// A library's outward counters of today for `hub libraries`, empty when there are
/// none: `  today: 2 requests, 1 in, 3 answers, 40 reads, 5 refused`.
fn today_text(today: &shelfgauge::hub::operator::LibraryDay) -> String {
    if today.is_empty() {
        return String::new();
    }
    format!(
        "  today: {} requests, {} in, {} answers, {} reads, {} shared, {} letters, {} refused",
        today.requests_sent,
        today.mailbox_received,
        today.replies,
        today.audience_reads + today.shared_reads,
        today.copies_shared,
        today.letters_sent + today.letters_replied + today.letters_automatic,
        today.refused_total()
    )
}

/// Refusals by code as `rate_limited 3, mailbox_full 1`, or `none`.
fn refusals_text(refused: &std::collections::BTreeMap<String, u64>) -> String {
    if refused.is_empty() {
        return "none".to_owned();
    }
    (refused.iter())
        .map(|(code, n)| format!("{code} {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A library's standing for `hub libraries`: `  probation  unused  from 192.0.2.0/24`
/// or `  established`.
fn standing_text(standing: &shelfgauge::hub::Standing, now: i64) -> String {
    let mut text = String::new();
    if standing.established_at.is_some() {
        text.push_str("  established");
    }
    if standing.in_probation(now) {
        text.push_str("  probation");
    }
    if standing.first_used_at.is_none() {
        text.push_str("  unused");
    }
    if let Some(network) = &standing.reg_network {
        text.push_str(&format!("  from {network}"));
    }
    text
}

/// The start of a hub's public key, enough to compare it with its operator.
fn key_text(key: &[u8; 32]) -> String {
    key[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// One line of the operator log.
fn log_line(e: &shelfgauge::hub::operator::LogEntry) -> String {
    let mut line = format!("#{} {} {}", e.id, unix_time_text(e.at), e.action);
    if let Some(library) = e.library {
        line.push_str(&format!(" library={library}"));
    }
    if let Some(account) = e.account {
        line.push_str(&format!(" account={account}"));
    }
    if !e.detail.is_empty() {
        line.push_str(&format!(" {}", e.detail));
    }
    if !e.reason.is_empty() {
        line.push_str(&format!(" reason: {}", e.reason.replace('\n', " / ")));
    }
    line
}

/// Unix seconds as `2026-11-24 07:10 UTC`.
fn unix_time_text(at: i64) -> String {
    shelfgauge::hub::operator::time_text(at)
}

/// `shelfgauge hub status` for people.
fn print_status(r: &shelfgauge::hub::StatusReport, config: &shelfgauge::hub::config::HubConfig) {
    match (&r.hub_version, r.serving) {
        (Some(version), true) => println!(
            "Serving: yes, shelfgauge {version} (process {}), status {} s old",
            r.pid.unwrap_or(0),
            r.status_age_secs.unwrap_or(0)
        ),
        _ => println!("Serving: no"),
    }
    println!(
        "Protocol: {}..={}  registration: {}  this command: shelfgauge {}",
        r.protocol.min, r.protocol.max, r.registration, r.version
    );
    let c = &r.counts;
    println!(
        "Libraries: {}{} ({} suspended, {} new in 24 h)",
        c.libraries,
        match r.max_libraries {
            0 => String::new(),
            n => format!(" of {n}"),
        },
        c.suspended_libraries,
        c.new_libraries_day
    );
    println!(
        "Registrations: {} in the last hour, {} in 24 h{}  in probation: {}  \
         established: {}",
        c.registrations_hour,
        c.new_libraries_day,
        match r.registration_paused_until {
            Some(until) => format!("  paused until {}", unix_time_text(until)),
            None => String::new(),
        },
        c.in_probation,
        c.established
    );
    println!(
        "Accounts: {} ({} suspended)  devices: {}  publications: {}",
        c.accounts, c.suspended_accounts, c.devices, c.publications
    );
    println!(
        "Stored: {}  accepting new data: {}",
        usage_text(c.bytes, r.max_total_bytes),
        if r.accepting { "yes" } else { "no" }
    );
    if let Some(counters) = &r.counters {
        println!(
            "Held calls: {} of {} (answered at once over a cap since the start: {})",
            counters.held,
            counters
                .max_held_calls
                .unwrap_or_else(|| config.max_held_calls()),
            counters.held_over_cap
        );
        if let Some(machine) = &counters.machine {
            println!("Machine limits: {machine}");
        }
        println!(
            "Waiting for the database (last minute): median {} ms, 95 % {} ms; load shed {} \
             times in the last hour",
            counters.wait_p50_ms, counters.wait_p95_ms, counters.shed_last_hour
        );
        println!(
            "Refused by a limit: {} in the last hour; today: {}",
            counters.refused_last_hour,
            refusals_text(&counters.refused_today)
        );
    }
    println!(
        "Today: {}{}",
        day_text(&r.today),
        match r.mail_paused_until {
            Some(until) => format!("  mail paused until {}", unix_time_text(until)),
            None => String::new(),
        }
    );
    println!(
        "Mailboxes: {} records, {} bytes  granted readers: {}",
        c.mailbox_records, c.mailbox_bytes, c.read_tokens
    );
    if r.warnings.is_empty() {
        println!("No warnings.");
    }
    for warning in &r.warnings {
        println!("warning: {warning}");
    }
}

/// A library's quotas as `max 1073741824 bytes, no publication limit`.
fn quota_text(quotas: &shelfgauge::hub::config::QuotasConfig) -> String {
    let limit = |n: u64, what: &str| match n {
        0 => format!("no {what} limit"),
        n => format!("max {n} {what}s"),
    };
    format!(
        "{}, {}",
        limit(quotas.max_bytes, "byte"),
        limit(quotas.max_publications, "publication")
    )
}

/// The exporter of a library's annotations, linking to the configured server address.
fn exporter(library: &Library, config: &Config) -> Exporter {
    let urls = web::Urls::new(&config.server.base_path);
    Exporter::new(
        library.annotations_dir(),
        &web::display_url(&config.server, &urls),
    )
}

/// `shelfgauge annotations export`: rewrites every export file (of every profile, or
/// of `profile`) and removes stale ones.
fn export_annotations(
    library: &Library,
    config: &Config,
    profile: Option<&str>,
) -> anyhow::Result<()> {
    let index = shelfgauge::storage::open_writer(&library.db_path())
        .with_context(|| format!("cannot open the index {}", library.db_path().display()))?;
    let user = open_userdata(library)?;
    let user = user.lock();
    let exporter = exporter(library, config);
    attach::move_old_exports(&user, &exporter)?;
    let (only, dir) = match profile {
        Some(name) => {
            let profile = find_profile(&user, name)?;
            (
                Some(profile.id),
                exporter.profile_dir(profile.id, &profile.name),
            )
        }
        None => (None, library.annotations_dir()),
    };
    let summary = attach::export_all(&index, &user, &exporter, only)?;
    println!(
        "Exported {} annotations of {} books to {}; removed {} stale files.",
        summary.annotations,
        summary.files,
        dir.display(),
        summary.removed
    );
    Ok(())
}

/// The profile named `name`; an unknown name is an error that lists the profiles.
fn find_profile(user: &rusqlite::Connection, name: &str) -> anyhow::Result<Profile> {
    if let Some(profile) = profile_store::by_name(user, name)? {
        return Ok(profile);
    }
    let names: Vec<String> = profile_store::list(user)?
        .into_iter()
        .map(|p| p.name)
        .collect();
    anyhow::bail!(
        "there is no profile named {name:?}; the profiles are: {}",
        names.join(", ")
    )
}

/// Refuses to take away the only admin password while config.toml has
/// `auth = "password"`: the next start would fail.
fn keep_last_admin_password(
    conn: &rusqlite::Connection,
    config: &Config,
    profile: &Profile,
) -> anyhow::Result<()> {
    if config.server.auth == AuthMode::Password
        && profile_store::holds_last_admin_password(conn, profile.id)?
    {
        anyhow::bail!(
            "{name} has the only admin password, and config.toml has `auth = \"password\"`: \
             without it shelfgauge would not start. Give another admin a password first \
             (`shelfgauge profiles set-password <name>`), or set `auth = \"none\"`; to \
             replace a forgotten password, run `shelfgauge profiles set-password {name}`",
            name = profile.name
        );
    }
    Ok(())
}

/// `shelfgauge profiles …`.
fn profiles(library: &Library, config: &Config, action: ProfilesAction) -> anyhow::Result<()> {
    let user = open_userdata(library)?;
    let conn = user.lock();
    match action {
        ProfilesAction::List => {
            for profile in profile_store::list(&conn)? {
                println!(
                    "{:>3}  {}  {}  {}  {}",
                    profile.id,
                    profile.name,
                    profile.role.as_str(),
                    if profile.has_pin { "PIN" } else { "no PIN" },
                    if profile.has_password {
                        "library password"
                    } else {
                        "no library password"
                    }
                );
            }
        }
        ProfilesAction::Add { name, admin } => {
            let role = if admin { Role::Admin } else { Role::Reader };
            let profile =
                profile_store::create(&conn, &name, 0, role, shelfgauge::annotations::now())?;
            println!(
                "Added the profile {} ({}).",
                profile.name,
                profile.role.as_str()
            );
        }
        ProfilesAction::Remove { name, yes } => {
            let profile = find_profile(&conn, &name)?;
            if profile_store::is_last_admin(&conn, profile.id)? {
                anyhow::bail!(
                    "{} is the last admin: make another profile an admin first \
                     (`shelfgauge profiles set-role NAME admin`)",
                    profile.name
                );
            }
            keep_last_admin_password(&conn, config, &profile)?;
            if !yes
                && !confirm(&format!(
                    "Delete the profile {} with its bookmarks, quotes and reading places? \
                 Its Markdown export is kept. [y/N] ",
                    profile.name
                ))?
            {
                println!("Nothing was deleted.");
                return Ok(());
            }
            profile_store::delete(&conn, profile.id)?;
            shelfgauge::profiles::admin_log::record(
                &conn,
                None,
                shelfgauge::profiles::admin_log::Act::ProfileDeleted,
                &profile.name,
                shelfgauge::annotations::now(),
            )?;
            println!("Deleted the profile {}.", profile.name);
        }
        ProfilesAction::Log => {
            use shelfgauge::profiles::admin_log;
            let entries = admin_log::recent(&conn, usize::MAX >> 1)?;
            for e in &entries {
                let who = match (&e.name, e.profile) {
                    (Some(name), _) => name.clone(),
                    (None, Some(id)) => format!("profile {id} (deleted)"),
                    (None, None) => "the command line".to_owned(),
                };
                let detail = if e.detail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", e.detail)
                };
                println!(
                    "{}  {who} {}{detail}",
                    shelfgauge::hub::operator::time_text(e.at),
                    admin_log::Act::text(&e.act)
                );
            }
            if entries.is_empty() {
                println!(
                    "No privileged acts in the last {} days.",
                    admin_log::KEEP_DAYS
                );
            }
        }
        ProfilesAction::SetRole { name, admin } => {
            let profile = find_profile(&conn, &name)?;
            let role = if admin { Role::Admin } else { Role::Reader };
            if role == profile.role {
                println!("{} is already {}.", profile.name, role.as_str());
                return Ok(());
            }
            if role == Role::Reader {
                keep_last_admin_password(&conn, config, &profile)?;
            }
            match profile_store::set_role(&conn, profile.id, role) {
                Ok(()) => {}
                Err(profile_store::ProfileError::LastAdmin) => anyhow::bail!(
                    "{} is the last admin: make another profile an admin first",
                    profile.name
                ),
                Err(e) => return Err(e.into()),
            }
            shelfgauge::profiles::admin_log::record(
                &conn,
                None,
                shelfgauge::profiles::admin_log::Act::Role,
                &format!("{}: {}", profile.name, role.as_str()),
                shelfgauge::annotations::now(),
            )?;
            println!("{} is now {}.", profile.name, role.as_str());
        }
        ProfilesAction::SetPassword { name } => {
            let profile = find_profile(&conn, &name)?;
            // Not while the database is locked: the prompt waits for the user.
            drop(conn);
            let entered = read_new_password(&profile.name)?;
            let hash = password::hash(&entered).map_err(|e| anyhow::anyhow!("{e}"))?;
            let conn = user.lock();
            let now = shelfgauge::annotations::now();
            profile_store::set_password_hash(&conn, profile.id, Some(&hash), now)?;
            let ended = session::end_password_sessions(&conn, profile.id, None)?;
            println!(
                "Set the library password of {}; signed out {ended} devices that logged in with \
                 the old one.",
                profile.name
            );
        }
        ProfilesAction::RemovePassword { name } => {
            let profile = find_profile(&conn, &name)?;
            keep_last_admin_password(&conn, config, &profile)?;
            let now = shelfgauge::annotations::now();
            profile_store::set_password_hash(&conn, profile.id, None, now)?;
            let ended = session::end_password_sessions(&conn, profile.id, None)?;
            println!(
                "Removed the library password of {}; signed out {ended} devices. The profile can be \
                 used only on this computer now.",
                profile.name
            );
        }
        ProfilesAction::RestoreBackup { name } => {
            let profile = find_profile(&conn, &name)?;
            let library = shelfgauge::hub_client::store::library(&conn)?
                .ok_or_else(|| anyhow::anyhow!("this library is not on a hub"))?;
            drop(conn);
            let client = shelfgauge::hub_client::HubClient::new(library.hub_url.clone());
            let restored = shelfgauge::hub_client::backup::restore(&user, &client, profile.id)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Put {restored} records of {} back on the hub from this library's backup.",
                profile.name
            );
        }
        ProfilesAction::ResetPin { name } => {
            let profile = find_profile(&conn, &name)?;
            profile_store::set_pin_hash(&conn, profile.id, None)?;
            let ended = shelfgauge::profiles::session::end_others(&conn, profile.id, None)?;
            println!(
                "Removed the PIN of {}; signed out {ended} sessions.",
                profile.name
            );
        }
    }
    Ok(())
}

/// `shelfgauge recovery …`: the library's recovery code and restores from it (V3
/// Phase 48.1), as on Settings → Hub.
fn recovery(library: &Library, action: RecoveryAction) -> anyhow::Result<()> {
    use shelfgauge::hub::operator::time_text;
    use shelfgauge::hub_client::vault::{self, RestoreError, Started};
    use shelfgauge::hub_client::{ClientError, HubClient, HubUrl, store as hub_store};

    let user = open_userdata(library)?;
    let now = shelfgauge::annotations::now();
    let on_hub = || -> anyhow::Result<hub_store::HubLibrary> {
        hub_store::library(&user.lock())?.ok_or_else(|| {
            anyhow::anyhow!(
                "this library is not on a hub; to restore a lost one here, run \
                 `shelfgauge recovery restore <hub> <handle>`"
            )
        })
    };
    let restore_error = |e: RestoreError| match e {
        RestoreError::Pending(at) => anyhow::anyhow!(
            "the hub hands the library out at {}; run the same command again then",
            time_text(at)
        ),
        e => anyhow::anyhow!("{e}"),
    };
    match action {
        RecoveryAction::Code { yes } => {
            let hub_library = on_hub()?;
            if let Some(made) = vault::made_at(&user.lock())?
                && !yes
                && !confirm(&format!(
                    "The library has a recovery code since {}: a new one voids it. Make a \
                     new code? [y/N] ",
                    time_text(made)
                ))?
            {
                println!("Nothing was changed.");
                return Ok(());
            }
            let client = HubClient::new(hub_library.hub_url.clone());
            let code =
                vault::make_code(&user, &client, &hub_library, now).map_err(|e| match e {
                    vault::VaultError::Client(e) if e.code() == Some("too_large") => {
                        anyhow::anyhow!(
                            "the library's vault is larger than the hub takes (its operator's \
                     max_vault_bytes)"
                        )
                    }
                    e => anyhow::anyhow!("{e}"),
                })?;
            tracing::info!("a new recovery code of the library was made");
            shelfgauge::profiles::admin_log::record(
                &user.lock(),
                None,
                shelfgauge::profiles::admin_log::Act::RecoveryCode,
                "",
                now,
            )?;
            println!(
                "The recovery code of @{} on {}:\n\n    {}\n\n\
                 It is shown only now: keep it as you would keep the library's folder. If \
                 this computer and every copy of the folder are lost, it restores the \
                 library on its hub (`shelfgauge recovery restore {} {} <folder>` on \
                 another computer, or Settings → Hub there), after a delay this library \
                 sees. It gives no one's personal notes.",
                hub_library.handle,
                hub_library.hub_url,
                code.grouped(),
                hub_library.hub_url,
                hub_library.handle,
            );
        }
        RecoveryAction::Status => {
            if let Some(restore) = vault::pending_restore(&user.lock())? {
                println!(
                    "A restore of @{} from {} waits here since {}; the hub hands the \
                     library out at {}{}.",
                    restore.handle,
                    restore.hub_url,
                    time_text(restore.started_at),
                    time_text(restore.ready_at),
                    if vault::finished(&user.lock())?.is_some() {
                        " (it did: finish it with the same command that started it)"
                    } else {
                        ""
                    }
                );
                return Ok(());
            }
            let hub_library = on_hub()?;
            let conn = user.lock();
            match vault::made_at(&conn)? {
                Some(made) => {
                    println!("The library has a recovery code since {}.", time_text(made))
                }
                None => println!(
                    "The library has no recovery code yet: `shelfgauge recovery code` makes one."
                ),
            }
            match vault::behind(&conn, now).map_err(|e| anyhow::anyhow!("{e}"))? {
                Some(Some(error)) => println!(
                    "Its vault on the hub is behind: the hub refused the last upload ({error})."
                ),
                Some(None) => println!("Its vault on the hub goes up with the next sync."),
                None => {}
            }
            drop(conn);
            let client = HubClient::new(hub_library.hub_url.clone());
            let state = client
                .vault_state(&hub_library.token)
                .map_err(|e| anyhow::anyhow!("{}", e.user_text()))?;
            match state.recovery {
                Some(pending) => println!(
                    "Someone started restoring this library from its code at {}; the hub \
                     hands it out at {}. Unless it is you, run `shelfgauge recovery cancel`.",
                    time_text(pending.started_at),
                    time_text(pending.ready_at)
                ),
                None => println!("No restore of this library waits on the hub."),
            }
        }
        RecoveryAction::Cancel => {
            let hub_library = on_hub()?;
            let client = HubClient::new(hub_library.hub_url.clone());
            match client.cancel_library_recovery(&hub_library.token) {
                Ok(()) => {
                    tracing::warn!("a restore of the library was cancelled here");
                    shelfgauge::profiles::admin_log::record(
                        &user.lock(),
                        None,
                        shelfgauge::profiles::admin_log::Act::RestoreCancelled,
                        "",
                        now,
                    )?;
                    println!("Cancelled the restore: the code's holder must start again.");
                }
                Err(ClientError::Hub { status: 404, .. }) => {
                    println!("No restore of this library waits on the hub.");
                }
                Err(e) => anyhow::bail!("{}", e.user_text()),
            }
        }
        RecoveryAction::Restore { hub, handle } => {
            let url = HubUrl::parse(&hub).map_err(|e| anyhow::anyhow!("the hub's address: {e}"))?;
            let handle = shelfgauge::hub::address::read_label(&handle)
                .ok_or_else(|| anyhow::anyhow!("{handle:?} is not a library's handle"))?;
            let waiting = vault::pending_restore(&user.lock())?;
            if let Some(waiting) = &waiting
                && (waiting.hub_url != url.to_string() || waiting.handle != handle)
            {
                anyhow::bail!(
                    "a restore of @{} from {} waits here; run `shelfgauge recovery forget` \
                     first to start another",
                    waiting.handle,
                    waiting.hub_url
                );
            }
            if !vault::is_fresh(&user.lock())? {
                anyhow::bail!("{}", vault::VaultError::NotFresh);
            }
            let code = read_recovery_code()?;
            set_hub_address(library, &url)?;
            if waiting.is_some() {
                vault::finish_restore(&user, |url| HubClient::new(url.clone()), &code, now)
                    .map_err(restore_error)?;
                shelfgauge::profiles::admin_log::record(
                    &user.lock(),
                    None,
                    shelfgauge::profiles::admin_log::Act::Restored,
                    &format!("@{handle}"),
                    now,
                )?;
                println!("{}", RESTORED);
                return Ok(());
            }
            let client = HubClient::new(url);
            let started =
                vault::start_restore(&user, &client, &handle, &code, now).map_err(restore_error)?;
            let act = match started {
                Started::Waiting(_) => shelfgauge::profiles::admin_log::Act::RestoreStarted,
                Started::Restored => shelfgauge::profiles::admin_log::Act::Restored,
            };
            shelfgauge::profiles::admin_log::record(
                &user.lock(),
                None,
                act,
                &format!("@{handle}"),
                now,
            )?;
            match started {
                Started::Waiting(at) => println!(
                    "Started the restore of @{handle}. The hub hands the library out at {} \
                     (the library, if it still runs, can cancel it until then): run the same \
                     command again then, with the code.",
                    time_text(at)
                ),
                Started::Restored => println!("{}", RESTORED),
            }
        }
        RecoveryAction::Forget => {
            let conn = user.lock();
            if vault::pending_restore(&conn)?.is_none() {
                println!("No restore waits here.");
            } else if vault::finished(&conn)?.is_some() {
                anyhow::bail!(
                    "the hub has handed the library out already: finish the restore with \
                     the code (the library's new token is kept only here)"
                );
            } else {
                vault::forget_restore(&conn)?;
                println!("Forgot the restore that waited here.");
            }
        }
    }
    Ok(())
}

/// What `shelfgauge recovery restore` says when the library is back.
const RESTORED: &str = "Restored the library: its members, keys and books on the hub are as \
                        they were, with a new token. Start shelfgauge here. Nobody's notes \
                        are kept on this computer: whoever wants it as their device signs in \
                        on My profile → Phone and devices with their hub password. Remove the \
                        lost computer from your devices on your phone.";

/// The library's recovery code: asked on the terminal without echo, or one line of
/// standard input.
fn read_recovery_code() -> anyhow::Result<shelfgauge_core::recovery::RecoveryCode> {
    let text = if std::io::stdin().is_terminal() {
        rpassword::prompt_password("The library's recovery code: ")?
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line
    };
    shelfgauge_core::recovery::RecoveryCode::parse(text.trim()).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Writes `url` as the hub's address into the library's config.toml, as Settings →
/// Hub does before a restore (the restored library uses it).
fn set_hub_address(library: &Library, url: &shelfgauge::hub_client::HubUrl) -> anyhow::Result<()> {
    use shelfgauge::config::edit::{edit_restart_keys, read, write};
    let path = library.config_path();
    let text = read(&path)?;
    let (mut new, _) = Config::parse_unvalidated(&text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if new.hub.url == url.to_string() {
        return Ok(());
    }
    new.hub.url = url.to_string();
    new.validate()
        .map_err(|e| anyhow::anyhow!("`{}` {}", e.key, e.message))?;
    let edited = edit_restart_keys(&text, &new)?;
    write(&path, &edited)?;
    tracing::info!("the hub's address was written to config.toml");
    Ok(())
}

/// A new password: asked twice on the terminal without echo, or one line of standard
/// input when it is not a terminal (for scripts; only the line break is removed, so
/// spaces stay part of the password). Checked like on My profile.
fn read_new_password(name: &str) -> anyhow::Result<String> {
    let entered = if std::io::stdin().is_terminal() {
        let first = rpassword::prompt_password(format!(
            "New library password of {name} (at least {} characters): ",
            password::MIN_CHARS
        ))?;
        password::check_format(&first).map_err(|e| anyhow::anyhow!("{e}"))?;
        let second = rpassword::prompt_password("Repeat the password: ")?;
        if first != second {
            anyhow::bail!("the two passwords differ; nothing was changed");
        }
        first
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let line = line.strip_suffix('\n').unwrap_or(&line);
        line.strip_suffix('\r').unwrap_or(line).to_owned()
    };
    password::check_format(&entered).map_err(|e| anyhow::anyhow!("{e}; nothing was changed"))?;
    Ok(entered)
}

/// Asks a yes/no question on the terminal; anything but `y`/`yes` is no.
fn confirm(question: &str) -> anyhow::Result<bool> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `shelfgauge errors`: lists the books that could not be parsed, one per line.
fn errors(library: &Library) -> anyhow::Result<()> {
    let index = shelfgauge::storage::open_writer(&library.db_path())
        .with_context(|| format!("cannot open the index {}", library.db_path().display()))?;
    let failed = shelfgauge::storage::books::failed_books(&index)?;
    for book in &failed {
        println!("{}: {}", book.path, book.message);
    }
    match failed.len() {
        0 => println!("No books with errors."),
        1 => println!("1 book could not be read."),
        n => println!("{n} books could not be read."),
    }
    Ok(())
}

/// `shelfgauge copy`: a copy of the library in `to` or beside its folder.
fn copy(library: &Library, to: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let chosen = to.is_some();
    let to = to.unwrap_or_else(|| {
        shelfgauge::copy::default_destination(library, shelfgauge::annotations::now())
    });
    let report = shelfgauge::copy::make(library, &to).map_err(|e| {
        let error = anyhow::Error::new(e);
        if chosen {
            error
        } else {
            error.context("cannot make the copy beside the library (`--to FILE` puts it elsewhere)")
        }
    })?;
    let written = std::fs::metadata(&report.path)
        .map(|m| m.len())
        .unwrap_or(0);
    println!(
        "Copied {} files ({}) into {} ({}).",
        report.entries.len(),
        size_text(report.bytes()),
        report.path.display(),
        size_text(written)
    );
    println!(
        "The copy holds the library's hub token and keys, and the personal keys of those \
         who made this computer their device: whoever has it is the library and reads their \
         notes. Keep it as safe as the library. To restore, unpack it into the folder with \
         the books."
    );
    Ok(())
}

/// `shelfgauge copy --check FILE`: what a copy holds.
fn check_copy(file: &std::path::Path) -> anyhow::Result<()> {
    let report = shelfgauge::copy::check(file)?;
    for (name, size) in &report.entries {
        println!("{name}  {}", size_text(*size));
    }
    println!(
        "{} files ({}); the archive reads through without errors.",
        report.entries.len(),
        size_text(report.bytes())
    );
    Ok(())
}

fn open_userdata(library: &Library) -> anyhow::Result<UserData> {
    let path = library.userdata_path();
    UserData::open(&path).with_context(|| format!("cannot open {}", path.display()))
}

/// The default command: serves the library, scanning it in the background.
fn serve(
    library: Library,
    config: &Config,
    overrides: &ConfigOverrides,
    scan: bool,
) -> anyhow::Result<()> {
    // Fail fast, before touching the index: no admin can log in from other devices,
    // unsafe bind address or busy port.
    let auth = web::Auth::from_config(&config.server);
    if auth == web::Auth::Password {
        let userdata = open_userdata(&library)?;
        if !profile_store::admin_has_password(&userdata.lock())? {
            return Err(web::WebError::NoAdminPassword.into());
        }
    }
    let listener = web::bind(&config.server, auth)?;
    let db_path = library.db_path();
    // The writer creates and migrates the database; readers need it to exist.
    let writer = shelfgauge::storage::open_writer(&db_path)
        .with_context(|| format!("cannot open the index {}", db_path.display()))?;
    let pool = shelfgauge::storage::open_read_pool(&db_path, READ_POOL_SIZE)
        .with_context(|| format!("cannot open the index {}", db_path.display()))?;
    drop(writer);

    let userdata = Arc::new(open_userdata(&library)?);
    let exporter = exporter(&library, config);
    if let Err(e) = attach::move_old_exports(&userdata.lock(), &exporter) {
        tracing::warn!(error = %e, "cannot move the first profile's export into its folder");
    }
    // One handle for the handlers and the scan: the settings page swaps it.
    let live = LiveConfig::new(config.clone());
    let background = {
        let (library, userdata, exporter, live) = (
            library.clone(),
            Arc::clone(&userdata),
            exporter.clone(),
            live.clone(),
        );
        Arc::new(
            BackgroundScan::new(library.clone(), Vec::new())
                .with_config(live.clone())
                .after_complete_scan(move || {
                    let retention = live.get().annotations.removed_book_retention_days;
                    if let Err(e) =
                        attach::cleanup_library(&library, &userdata, &exporter, retention)
                    {
                        tracing::error!(
                            error = %e,
                            "cannot clean up the annotations of removed books"
                        );
                    }
                }),
        )
    };
    let state = web::AppState::new(library, config, pool, Arc::clone(&background))
        .with_config(live, overrides.clone())
        .with_annotations(userdata, exporter);
    let url = web::display_url(&config.server, state.urls());
    let sync_state = state.clone();
    let restart = state.restart();
    let router = web::router(state);

    // Handlers may parse books on blocking threads, which need the parser stack.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(PARSER_STACK_SIZE)
        .build()
        .context("cannot start the async runtime")?;
    let result = runtime.block_on(async {
        let signal = shutdown_signal().context("cannot listen for Ctrl+C")?;
        let restarting = Arc::clone(&restart);
        // Ctrl+C, or a restart asked for on the settings page.
        let shutdown = async move {
            tokio::select! {
                () = signal => {}
                () = restarting.wait() => eprintln!("Restarting…"),
            }
        };
        println!("Serving {url}  (Ctrl+C to stop)");
        if scan {
            background.start(shelfgauge::scanner::ScanTrigger::Startup);
        }
        let sync = web::hub_sync::start(sync_state);
        let served = web::serve(listener, router, shutdown).await;
        sync.abort();
        served.context("the web server failed")
    });
    // The writer commits what it has received before the scan thread ends.
    if background.is_running() {
        eprintln!("Stopping the scan…");
    }
    background.shutdown();
    runtime.shutdown_timeout(Duration::from_secs(1));
    if result.is_ok() && restart.requested() {
        return restart_program();
    }
    result
}

/// Starts this program again with the same arguments, in place of this process where
/// the system allows it (Unix), else as a new process before this one exits.
fn restart_program() -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("cannot find this program to restart it")?;
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Returns only if it failed.
        let error = command.exec();
        Err(anyhow::Error::new(error).context("cannot restart"))
    }
    #[cfg(not(unix))]
    {
        command.spawn().context("cannot restart")?;
        Ok(())
    }
}

/// Listens for Ctrl+C (and SIGTERM on Unix); the returned future completes on the first
/// signal, and a second Ctrl+C then exits at once.
///
/// The listeners are registered right away (inside the runtime), so a Ctrl+C that comes
/// as soon as the URL is printed is not lost.
#[cfg(unix)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        announce_shutdown();
        tokio::spawn(async move {
            if interrupt.recv().await.is_some() {
                std::process::exit(130);
            }
        });
    })
}

/// Listens for Ctrl+C; the returned future completes on the first one, and a second one
/// then exits at once.
#[cfg(windows)]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        ctrl_c.recv().await;
        announce_shutdown();
        tokio::spawn(async move {
            if ctrl_c.recv().await.is_some() {
                std::process::exit(130);
            }
        });
    })
}

fn announce_shutdown() {
    eprintln!("Shutting down… (press Ctrl+C again to quit immediately)");
}

/// `shelfgauge scan`: updates the index and prints a summary.
fn scan(library: &Library, config: &Config) -> anyhow::Result<()> {
    let _span = tracing::info_span!("scan", trigger = %"cli").entered();
    let mut conn = shelfgauge::storage::open_writer(&library.db_path())
        .with_context(|| format!("cannot open the index {}", library.db_path().display()))?;
    let registry = config.scan.registry();
    let progress = ScanProgress::default();
    let cancel = AtomicBool::new(false);
    let scanner = Scanner {
        library,
        exclude: &config.scan.exclude,
        registry: &registry,
        reread: false,
        limits: ReadLimits::default(),
        threads: 0,
        progress: &progress,
        cancel: &cancel,
    };
    let started = Instant::now();
    let finished = AtomicBool::new(false);
    let summary = std::thread::scope(|scope| {
        if std::io::stderr().is_terminal() {
            scope.spawn(|| show_progress(&progress, &finished));
        }
        let result = scanner.run(&mut conn);
        finished.store(true, Ordering::Relaxed);
        result
    })?;
    if !summary.cancelled {
        let user = open_userdata(library)?;
        attach::cleanup_library(
            library,
            &user,
            &exporter(library, config),
            config.annotations.removed_book_retention_days,
        )
        .context("cannot clean up the annotations of removed books")?;
    }
    println!(
        "Scanned {} in {:.1} s: {} added, {} updated, {} moved, {} removed, {} unchanged, \
         {} errors ({} parsed){}{}.",
        library.root().display(),
        started.elapsed().as_secs_f64(),
        summary.added,
        summary.updated,
        summary.moved,
        summary.removed,
        summary.unchanged,
        summary.errors,
        summary.parsed,
        if summary.not_books > 0 {
            format!(", {} not books", summary.not_books)
        } else {
            String::new()
        },
        if summary.skipped > 0 {
            format!(", {} skipped (non-UTF-8 paths)", summary.skipped)
        } else {
            String::new()
        }
    );
    Ok(())
}

/// Redraws a progress line on stderr until `finished` is set.
fn show_progress(progress: &ScanProgress, finished: &AtomicBool) {
    let mut stderr = std::io::stderr();
    while !finished.load(Ordering::Relaxed) {
        let p = progress.snapshot();
        let line = match p.phase {
            ScanPhase::Indexing if p.total > 0 => {
                format!("Indexing: {} / {} ({} errors)", p.done, p.total, p.errors)
            }
            ScanPhase::Indexing | ScanPhase::Finishing | ScanPhase::Done => "Finishing…".to_owned(),
            _ => "Looking for changes…".to_owned(),
        };
        let _ = write!(stderr, "\r\x1b[2K{line}");
        let _ = stderr.flush();
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = write!(stderr, "\r\x1b[2K");
    let _ = stderr.flush();
}
