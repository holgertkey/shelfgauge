//! Command-line interface definition and logging setup.

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use shelfgauge::config::ConfigOverrides;
use shelfgauge::logging::{self, LogFormat, LogOptions};

/// Index a folder of ebooks and browse it in a local web library.
///
/// Without a subcommand, shelfgauge serves the library at PATH (default: the current
/// directory) and updates its index in the background.
#[derive(Debug, Parser)]
#[command(
    name = "shelfgauge",
    version = shelfgauge::VERSION,
    about,
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// The subcommand; serve when omitted.
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Arguments of the default (serve) mode.
    #[command(flatten)]
    pub serve: ServeArgs,

    /// Increase log verbosity (-v: debug, -vv: trace); overrides RUST_LOG.
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub verbose: u8,

    /// Log at trace level, the same as -vv; overrides RUST_LOG.
    #[arg(long, global = true)]
    pub trace: bool,

    /// Log line format: text, or json (one object per line, for log collectors).
    #[arg(
        long,
        value_enum,
        default_value_t,
        global = true,
        value_name = "FORMAT"
    )]
    pub log_format: LogFormatArg,
}

/// The `--log-format` values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum LogFormatArg {
    /// Human-readable lines.
    #[default]
    Text,
    /// One JSON object per line.
    Json,
}

impl From<LogFormatArg> for LogFormat {
    fn from(arg: LogFormatArg) -> Self {
        match arg {
            LogFormatArg::Text => Self::Text,
            LogFormatArg::Json => Self::Json,
        }
    }
}

impl Cli {
    /// The log verbosity for [`log_filter`]: the `-v` count, at least 2 with `--trace`.
    pub fn log_level(&self) -> u8 {
        if self.trace {
            self.verbose.max(2)
        } else {
            self.verbose
        }
    }
}

/// Arguments of the default mode: serve the library.
#[derive(Debug, Clone, Default, PartialEq, Eq, Args)]
pub struct ServeArgs {
    /// Library directory (default: the current directory).
    pub path: Option<PathBuf>,

    /// Port to listen on (overrides `server.port`).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    pub port: Option<u16>,

    /// Address to listen on (overrides `server.bind`).
    #[arg(long)]
    pub bind: Option<IpAddr>,

    /// Do not update the index on startup.
    #[arg(long)]
    pub no_scan: bool,
}

/// Subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Update the library index and exit.
    Scan {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// List the books that could not be read at the last scan, with the reason.
    ///
    /// Files that could not be opened at all (I/O errors) are not recorded: they are
    /// logged by `scan` and tried again at the next scan.
    Errors {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Work with bookmarks and quotes (`annotations export`: rewrite their Markdown export).
    #[command(subcommand)]
    Annotations(AnnotationsCommand),
    /// Manage the profiles of the people who read here (`profiles list`, `add`,
    /// `remove`, `set-role`, `log`, `reset-pin`, `set-password`, `remove-password`,
    /// `restore-backup`).
    #[command(subcommand)]
    Profiles(ProfilesCommand),
    /// The library's recovery code on its hub (`recovery code`, `status`, `cancel`),
    /// and restoring a lost library from it into a fresh one here (`recovery restore`,
    /// `forget`).
    #[command(subcommand)]
    Recovery(RecoveryCommand),
    /// Make a copy of the library: one `.zip` of its `.shelfgauge/` folder (the
    /// databases whole while the library runs, the caches left out), beside the
    /// library's folder unless `--to` says where. The copy holds the library's hub
    /// token and keys: keep it as safe as the library. To restore, unpack it into the
    /// folder with the books. `copy --check FILE` lists what a copy holds.
    Copy {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
        /// The file to write (it must not exist).
        #[arg(long, value_name = "FILE")]
        to: Option<PathBuf>,
        /// List what the copy FILE holds instead of making one.
        #[arg(long, value_name = "FILE", conflicts_with_all = ["path", "to"])]
        check: Option<PathBuf>,
    },
    /// Run a hub: encrypted books and reading data for the phones and other devices of
    /// shelfgauge libraries (`hub status`, `libraries`, `library`, `account`, `log`
    /// show it; `invite`, `registration`, `deny`, `probation`, `quota`, `takedown`,
    /// `delete-library`, `notice` and `reload` manage it; `hub limits` lists its
    /// settings; `hub check` checks its hub.toml, `hub check <url>` compares a hub's
    /// reader app with this build).
    Hub(HubArgs),
}

/// `shelfgauge hub` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
#[command(args_conflicts_with_subcommands = false)]
pub struct HubArgs {
    /// What to do; serve the hub when omitted.
    #[command(subcommand)]
    pub command: Option<HubCommand>,

    /// The hub's data directory (default: the current directory). A new hub is created
    /// only in a directory given here.
    #[arg(long, global = true, value_name = "DIR")]
    pub data: Option<PathBuf>,
}

/// `shelfgauge hub` subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum HubCommand {
    /// Delete a publication, whichever library it belongs to, and refuse its id from
    /// now on; its library's admin is told the reason.
    Takedown {
        /// The publication id (32 hex digits, from its /r/<id> link).
        id: String,
        /// Why (told to the library's admin, kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// List the libraries: internal id, state, age, last activity, accounts, devices,
    /// usage against the quota, own quotas (no handles, names or secrets).
    Libraries,
    /// Show one library in detail (the number from `hub libraries`) with the operator
    /// log's entries about it; `suspend` or `resume` it, `establish` or
    /// `unestablish` it, or `reset-keys` (it lost its keys).
    Library {
        /// The library's internal number.
        library: i64,
        /// Suspend or resume it.
        #[command(subcommand)]
        change: Option<StateCommand>,
    },
    /// Show, suspend, resume or delete one account (a complaint about one person), by
    /// its address `name.library`. The library's own account goes with its library.
    Account {
        /// The address, e.g. olga.smiths.
        address: String,
        /// What to do; show it when omitted.
        #[command(subcommand)]
        change: Option<AccountCommand>,
    },
    /// Show, set or clear the operator's message to everyone (in /api/info, the
    /// libraries' settings and the reader).
    Notice {
        /// The message (one paragraph, at most 500 characters); show it when omitted.
        text: Option<String>,
        /// Remove the message.
        #[arg(long, conflicts_with = "text")]
        clear: bool,
    },
    /// Show the hub's state: whether it serves, its version, libraries and accounts,
    /// storage, held calls, refusals by limit, and warnings (`[watch]`).
    Status {
        /// Print JSON (for scripts such as shelfgauge-hub-watch).
        #[arg(long)]
        json: bool,
    },
    /// Print the operator log, newest first: every managing command with its reason.
    Log {
        /// Only the entries about this library.
        #[arg(long, value_name = "N")]
        library: Option<i64>,
        /// The most entries printed.
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Create a one-time invite code for creating a library on this hub.
    Invite,
    /// Show who may create libraries and how many came lately; set it to `open`,
    /// `invite` or `closed` (hub.toml, then a reload), or `pause` it for a while.
    Registration {
        /// What to do; show it when omitted.
        #[command(subcommand)]
        change: Option<RegistrationCommand>,
    },
    /// Show whether mail (letters, access and book requests, libraries' answers) is
    /// paused, and the day's counts; `pause` all of it for a while (an emergency), or
    /// `resume` it.
    Mail {
        /// What to do; show it when omitted.
        #[command(subcommand)]
        change: Option<MailCommand>,
    },
    /// List the networks no library may be registered from; `add` or `remove` one.
    Deny {
        /// What to do; list them when omitted.
        #[command(subcommand)]
        change: Option<DenyCommand>,
    },
    /// List the other hubs this one knows (the key pinned, the calls sent and accepted),
    /// or change with which it exchanges (`[network] exchange` in hub.toml).
    Peers {
        /// What to do; list them when omitted.
        #[command(subcommand)]
        change: Option<PeersCommand>,
    },
    /// End a library's probation now, or extend it (the number from `hub libraries`).
    Probation {
        /// The library's internal number.
        library: i64,
        /// What to do.
        #[command(subcommand)]
        change: ProbationCommand,
    },
    /// Check the hub.toml of the data directory (and its terms file) as a start or a
    /// reload would, with warnings about risky values; with URL, instead check that
    /// the hub at URL serves exactly this build's reader app (run it with the hub's
    /// version; needs no data directory).
    Check {
        /// The hub's address, e.g. https://hub.shelfgauge.org.
        url: Option<String>,
    },
    /// Make the hub serving the data directory read its hub.toml and terms file again
    /// (SIGHUP; Unix only). The file is checked first; the [server] keys and
    /// limits.max_blob_bytes need a restart.
    Reload,
    /// List every setting in force with where its value comes from (default or
    /// hub.toml), the fixed limits of the protocol, and the libraries' own quotas.
    Limits,
    /// Delete a library with its accounts, devices, books and reading data (the number
    /// from `hub libraries`).
    DeleteLibrary {
        /// The library's internal number.
        library: i64,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
        /// Delete a library that is not suspended (plain abuse); else suspend it first,
        /// so its members can export their data.
        #[arg(long)]
        now: bool,
    },
    /// Show or set a library's own quotas, which replace the hub's `[quotas]`: a
    /// number (bytes may end in KiB, MiB, GiB or TiB), 0 for no limit, or `default`
    /// for the hub's value.
    Quota {
        /// The library's internal number.
        library: i64,
        /// Stored bytes: its publications and the records of all its accounts.
        #[arg(long, value_name = "SIZE", value_parser = parse_quota_bytes)]
        max_bytes: Option<QuotaValue>,
        /// Publications.
        #[arg(long, value_name = "N", value_parser = parse_quota_count)]
        max_publications: Option<QuotaValue>,
        /// Why (needed for a change; told to the library's admin, kept in the operator
        /// log).
        #[arg(long)]
        reason: Option<String>,
    },
}

/// `shelfgauge hub library <n> suspend|resume`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum StateCommand {
    /// Stop everything but reading: no publishing, invites, pushes or other changes;
    /// its members keep signing in, reading and exporting their data. The library's
    /// admin is told the reason.
    Suspend {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Lift a suspension.
    Resume {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Make the library established now (it can no longer change its handle, and a
    /// deletion retires it): the "official status", which says nothing about who is
    /// behind it.
    Establish {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Take the established status away; it counts its days online from 0 again.
    Unestablish {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Remove the keys and the card of a library that lost its keys (a lost computer
    /// without a backup), so it can publish new ones: readers who pinned the old keys
    /// see an unsigned change and are warned. Only when its admin asks.
    ResetKeys {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
}

/// `shelfgauge hub registration …`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum RegistrationCommand {
    /// Anyone who reaches the hub may create a library (with the proof of work).
    Open {
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Only with an invite code from `shelfgauge hub invite`.
    Invite {
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Nobody may create a library, not even with an invite code.
    Closed {
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Create no libraries for a while (a flood), whatever the setting.
    Pause {
        /// How long: a number with s, m, h or d (e.g. 2h).
        #[arg(long = "for", value_name = "DURATION", value_parser = parse_duration)]
        duration: i64,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Lift a pause.
    Resume {
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
}

/// `shelfgauge hub mail …`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum MailCommand {
    /// Refuse every letter (also within one library) and every record written into a
    /// library's mailbox or with a reply token for a while; reading goes on.
    Pause {
        /// How long: a number with s, m, h or d (e.g. 2h).
        #[arg(long = "for", value_name = "DURATION", value_parser = parse_duration)]
        duration: i64,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Lift a pause.
    Resume {
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
}

/// The actions of `shelfgauge hub peers`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum PeersCommand {
    /// Exchange with a hub, also when `[network] exchange` is "listed".
    Allow {
        /// The hub's name (e.g. hub.example.org).
        hub: String,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Exchange nothing with a hub.
    Deny {
        /// The hub's name.
        hub: String,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Forget a hub's pinned key: the next contact pins the one it publishes then. Only
    /// after its operator confirmed the new key: whoever holds the name then is taken
    /// for that hub, with everything its people were given here.
    ForgetKey {
        /// The hub's name.
        hub: String,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
}

/// `shelfgauge hub deny …`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DenyCommand {
    /// Refuse new libraries from a network (an address or a CIDR range, e.g.
    /// 192.0.2.0/24 or 2001:db8::/48).
    Add {
        /// The network.
        network: String,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
    /// Allow a network again.
    Remove {
        /// The network as `hub deny` lists it.
        network: String,
        /// Why (kept in the operator log).
        #[arg(long)]
        reason: String,
    },
}

/// `shelfgauge hub probation <n> …`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ProbationCommand {
    /// End it now (a library the operator knows).
    End {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Extend it by some days from its end.
    Extend {
        /// Days to add.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=3650))]
        days: u32,
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
}

/// Seconds of a duration such as `90s`, `30m`, `2h` or `7d` (at most a year).
fn parse_duration(text: &str) -> Result<i64, String> {
    let text = text.trim();
    let split = text.len().saturating_sub(1);
    let (number, unit) = text.split_at(split);
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err("give a number with s, m, h or d, e.g. 2h".to_owned()),
    };
    let number: i64 = number
        .parse()
        .map_err(|_| "give a number with s, m, h or d, e.g. 2h".to_owned())?;
    let secs = number.saturating_mul(unit);
    if !(1..=366 * 86_400).contains(&secs) {
        return Err("must be between 1 s and a year".to_owned());
    }
    Ok(secs)
}

/// `shelfgauge hub account <address> …`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AccountCommand {
    /// Make the account read only (signing in, reading and export stay); its library's
    /// admin is told the reason.
    Suspend {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Lift the account's suspension.
    Resume {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
    },
    /// Delete the account with its devices and reading data (a suspended one, or any
    /// with --now).
    Delete {
        /// Why (told to the library's admin).
        #[arg(long)]
        reason: String,
        /// Delete an account that is not suspended.
        #[arg(long)]
        now: bool,
    },
}

/// A value of `shelfgauge hub quota`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaValue {
    /// `default`: the hub's value.
    Default,
    /// A limit; 0 = no limit.
    Limit(u64),
}

impl QuotaValue {
    /// The library's own value: `None` for the hub's.
    pub fn own(self) -> Option<u64> {
        match self {
            Self::Default => None,
            Self::Limit(n) => Some(n),
        }
    }
}

/// Parses a count or `default`.
fn parse_quota_count(text: &str) -> Result<QuotaValue, String> {
    match text.trim() {
        "default" => Ok(QuotaValue::Default),
        n => n
            .parse()
            .map(QuotaValue::Limit)
            .map_err(|_| format!("{text:?} is not a number or `default`")),
    }
}

/// Parses a size (`500MiB`, `2GiB`, `1048576`) or `default`.
fn parse_quota_bytes(text: &str) -> Result<QuotaValue, String> {
    let trimmed = text.trim();
    if trimmed == "default" {
        return Ok(QuotaValue::Default);
    }
    let (number, unit) = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .map_or((trimmed, ""), |i| trimmed.split_at(i));
    let factor: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        _ => {
            return Err(format!(
                "{text:?} is not a size (e.g. `500MiB`, `2GiB`) or `default`"
            ));
        }
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .map(QuotaValue::Limit)
        .ok_or_else(|| format!("{text:?} is not a size (e.g. `500MiB`, `2GiB`) or `default`"))
}

/// `shelfgauge profiles` subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ProfilesCommand {
    /// List the profiles: id, name, role and whether they have a PIN.
    List {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Add a profile (a reader unless --admin), without a PIN.
    Add {
        /// The name (1 to 32 characters).
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
        /// Give it the admin role (settings, rescans, profiles).
        #[arg(long)]
        admin: bool,
    },
    /// Delete a profile with its bookmarks, quotes and reading places (its Markdown
    /// export is kept). The last admin cannot be deleted.
    Remove {
        /// The profile's name.
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
        /// Do not ask for confirmation.
        #[arg(long, short)]
        yes: bool,
    },
    /// Show the log of privileged acts on this computer (the newest first): the
    /// library's recovery code, restores, roles, deleted profiles, and people who made
    /// this computer their device.
    Log {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Make a profile an admin or a reader (the last admin stays one).
    SetRole {
        /// The profile's name.
        name: String,
        /// The new role.
        #[arg(value_parser = ["admin", "reader"])]
        role: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Remove a profile's PIN (a forgotten PIN of an admin) and sign out its devices.
    ResetPin {
        /// The profile's name.
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Set a profile's password, the login from other devices (asked on the terminal
    /// without echo, or read as one line from standard input).
    SetPassword {
        /// The profile's name.
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Remove a profile's password (a forgotten one) and sign out the devices that
    /// logged in with it.
    RemovePassword {
        /// The profile's name.
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Put a member's notes, positions and shelf back on the hub from this library's
    /// sealed backup (after the hub lost them); the hub takes them only into an account
    /// whose devices have written nothing since.
    RestoreBackup {
        /// The profile's name.
        name: String,
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
}

/// `shelfgauge recovery` subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum RecoveryCommand {
    /// Make the library's recovery code (a new one voids the old) and print it once;
    /// its sealed vault goes to the hub at once and follows the library's changes.
    Code {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
        /// Do not ask before replacing an existing code.
        #[arg(long, short)]
        yes: bool,
    },
    /// Show whether the library has a code, whether its vault on the hub is current,
    /// and a restore someone started with the code.
    Status {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Cancel a restore of this library someone started with its code.
    Cancel {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
    /// Restore a lost library from its recovery code into a fresh library here (not on
    /// a hub, no profiles but the owner's). The code is asked on the terminal without
    /// echo, or read as one line from standard input. The hub hands the library out
    /// after its delay: run the same command again then to finish.
    Restore {
        /// The hub's address, e.g. https://hub.shelfgauge.org.
        hub: String,
        /// The library's handle on it (its address without the hub).
        handle: String,
        /// Library directory (default: the current directory; a library is made in a
        /// directory given here).
        path: Option<PathBuf>,
    },
    /// Forget a restore that waits here (to start another).
    Forget {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
    },
}

/// `shelfgauge annotations` subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AnnotationsCommand {
    /// Rewrite the Markdown export (.shelfgauge/annotations/) from the database and exit.
    Export {
        /// Library directory (default: the current directory).
        path: Option<PathBuf>,
        /// Only this profile's export (default: every profile).
        #[arg(long)]
        profile: Option<String>,
    },
}

/// What to run, resolved from the parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Serve the library (and scan in the background unless `scan` is false).
    Serve {
        /// Whether to update the index on startup.
        scan: bool,
    },
    /// Update the index and exit.
    Scan,
    /// Rewrite the annotation export (of one profile, or of all) and exit.
    ExportAnnotations {
        /// The profile's name; `None` for every profile.
        profile: Option<String>,
    },
    /// Manage the profiles and exit.
    Profiles(ProfilesAction),
    /// The library's recovery code, or a restore from it, and exit.
    Recovery(RecoveryAction),
    /// List the books that could not be parsed and exit.
    Errors,
    /// Make a copy of the library (into the file given, or beside the library) and exit.
    Copy {
        /// The file to write.
        to: Option<PathBuf>,
    },
    /// List what a copy of a library holds and exit (no library is opened).
    CheckCopy(PathBuf),
    /// Run or manage a hub (the path is its data directory).
    Hub(HubAction),
}

/// What `shelfgauge recovery` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Make a new code.
    Code {
        /// Whether not to ask before replacing one.
        yes: bool,
    },
    /// Show the code's and the vault's state.
    Status,
    /// Cancel a restore someone started.
    Cancel,
    /// Start or finish a restore.
    Restore {
        /// The hub's address as given.
        hub: String,
        /// The handle as given.
        handle: String,
    },
    /// Forget a waiting restore.
    Forget,
}

/// What `shelfgauge hub` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubAction {
    /// Serve the hub.
    Serve,
    /// Take a publication down.
    Takedown {
        /// The publication id as given.
        id: String,
        /// The reason.
        reason: String,
    },
    /// List the libraries.
    Libraries,
    /// Show one library, or suspend or resume it.
    Library {
        /// The internal id.
        library: i64,
        /// The change, if any.
        change: Option<StateCommand>,
    },
    /// Show or change one account.
    Account {
        /// The address as given.
        address: String,
        /// The change, if any.
        change: Option<AccountCommand>,
    },
    /// Show, set or clear the hub's notice.
    Notice {
        /// The new text.
        text: Option<String>,
        /// Whether to clear it.
        clear: bool,
    },
    /// Show the hub's state.
    Status {
        /// Whether to print JSON.
        json: bool,
    },
    /// Print the operator log.
    Log {
        /// Only this library's entries.
        library: Option<i64>,
        /// The most entries.
        limit: u32,
    },
    /// Create a hub invite code.
    Invite,
    /// Show or change who may create libraries.
    Registration {
        /// The change, if any.
        change: Option<RegistrationCommand>,
    },
    /// Show, pause or resume mail.
    Mail {
        /// The change, if any.
        change: Option<MailCommand>,
    },
    /// List or change the deny list.
    Deny {
        /// The change, if any.
        change: Option<DenyCommand>,
    },
    /// List the other hubs, or change the exchange with one.
    Peers {
        /// The change, if any.
        change: Option<PeersCommand>,
    },
    /// End or extend a library's probation.
    Probation {
        /// The internal id.
        library: i64,
        /// The change.
        change: ProbationCommand,
    },
    /// Check the data directory's hub.toml, or (with a URL) compare a hub's reader app
    /// with this build's.
    Check {
        /// The hub's address as given.
        url: Option<String>,
    },
    /// Reload a serving hub's hub.toml.
    Reload,
    /// List the settings in force.
    Limits,
    /// Delete a library.
    DeleteLibrary {
        /// The internal id.
        library: i64,
        /// The reason.
        reason: String,
        /// Whether a library that is not suspended may be deleted.
        now: bool,
    },
    /// Show or change a library's own quotas (`None`: unchanged).
    Quota {
        /// The internal id.
        library: i64,
        /// Stored bytes.
        max_bytes: Option<QuotaValue>,
        /// Publications.
        max_publications: Option<QuotaValue>,
        /// The reason of a change.
        reason: Option<String>,
    },
}

/// What `shelfgauge profiles` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfilesAction {
    /// List the profiles.
    List,
    /// Add a profile.
    Add {
        /// The name.
        name: String,
        /// Whether it is an admin.
        admin: bool,
    },
    /// Delete a profile.
    Remove {
        /// The name.
        name: String,
        /// Whether not to ask for confirmation.
        yes: bool,
    },
    /// Show the log of privileged acts.
    Log,
    /// Change a profile's role.
    SetRole {
        /// The name.
        name: String,
        /// Whether it becomes an admin.
        admin: bool,
    },
    /// Remove a profile's PIN.
    ResetPin {
        /// The name.
        name: String,
    },
    /// Set a profile's password.
    SetPassword {
        /// The name.
        name: String,
    },
    /// Remove a profile's password.
    RemovePassword {
        /// The name.
        name: String,
    },
    /// Restore a member's personal records on the hub from the sealed backup.
    RestoreBackup {
        /// The name.
        name: String,
    },
}

/// The resolved invocation: mode, library root and config overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// What to run.
    pub mode: Mode,
    /// The library root as given (default: the current directory).
    pub path: PathBuf,
    /// Whether PATH was given explicitly; only then may a new library be created.
    pub explicit_path: bool,
    /// Command-line config overrides.
    pub overrides: ConfigOverrides,
}

impl Cli {
    /// Resolves the parsed arguments into an [`Invocation`].
    pub fn invocation(self) -> Invocation {
        let current_dir = || PathBuf::from(".");
        match self.command {
            Some(Command::Scan { path }) => Invocation {
                mode: Mode::Scan,
                explicit_path: path.is_some(),
                path: path.unwrap_or_else(current_dir),
                overrides: ConfigOverrides::default(),
            },
            Some(Command::Copy {
                check: Some(file), ..
            }) => Invocation {
                mode: Mode::CheckCopy(file),
                explicit_path: false,
                path: current_dir(),
                overrides: ConfigOverrides::default(),
            },
            Some(Command::Copy { path, to, .. }) => Invocation {
                mode: Mode::Copy { to },
                explicit_path: false,
                path: path.unwrap_or_else(current_dir),
                overrides: ConfigOverrides::default(),
            },
            Some(Command::Errors { path }) => Invocation {
                mode: Mode::Errors,
                explicit_path: false,
                path: path.unwrap_or_else(current_dir),
                overrides: ConfigOverrides::default(),
            },
            Some(Command::Annotations(AnnotationsCommand::Export { path, profile })) => {
                Invocation {
                    mode: Mode::ExportAnnotations { profile },
                    explicit_path: false,
                    path: path.unwrap_or_else(current_dir),
                    overrides: ConfigOverrides::default(),
                }
            }
            Some(Command::Profiles(command)) => {
                let (action, path) = match command {
                    ProfilesCommand::List { path } => (ProfilesAction::List, path),
                    ProfilesCommand::Add { name, path, admin } => {
                        (ProfilesAction::Add { name, admin }, path)
                    }
                    ProfilesCommand::Remove { name, path, yes } => {
                        (ProfilesAction::Remove { name, yes }, path)
                    }
                    ProfilesCommand::ResetPin { name, path } => {
                        (ProfilesAction::ResetPin { name }, path)
                    }
                    ProfilesCommand::SetPassword { name, path } => {
                        (ProfilesAction::SetPassword { name }, path)
                    }
                    ProfilesCommand::RemovePassword { name, path } => {
                        (ProfilesAction::RemovePassword { name }, path)
                    }
                    ProfilesCommand::Log { path } => (ProfilesAction::Log, path),
                    ProfilesCommand::SetRole { name, role, path } => (
                        ProfilesAction::SetRole {
                            name,
                            admin: role == "admin",
                        },
                        path,
                    ),
                    ProfilesCommand::RestoreBackup { name, path } => {
                        (ProfilesAction::RestoreBackup { name }, path)
                    }
                };
                Invocation {
                    mode: Mode::Profiles(action),
                    explicit_path: false,
                    path: path.unwrap_or_else(current_dir),
                    overrides: ConfigOverrides::default(),
                }
            }
            Some(Command::Recovery(command)) => {
                let (action, path, explicit) = match command {
                    RecoveryCommand::Code { path, yes } => {
                        (RecoveryAction::Code { yes }, path, false)
                    }
                    RecoveryCommand::Status { path } => (RecoveryAction::Status, path, false),
                    RecoveryCommand::Cancel { path } => (RecoveryAction::Cancel, path, false),
                    RecoveryCommand::Restore { hub, handle, path } => {
                        // A restore goes into a new library on another computer.
                        let explicit = path.is_some();
                        (RecoveryAction::Restore { hub, handle }, path, explicit)
                    }
                    RecoveryCommand::Forget { path } => (RecoveryAction::Forget, path, false),
                };
                Invocation {
                    mode: Mode::Recovery(action),
                    explicit_path: explicit,
                    path: path.unwrap_or_else(current_dir),
                    overrides: ConfigOverrides::default(),
                }
            }
            Some(Command::Hub(args)) => {
                let action = match args.command {
                    None => HubAction::Serve,
                    Some(HubCommand::Takedown { id, reason }) => HubAction::Takedown { id, reason },
                    Some(HubCommand::Libraries) => HubAction::Libraries,
                    Some(HubCommand::Library { library, change }) => {
                        HubAction::Library { library, change }
                    }
                    Some(HubCommand::Account { address, change }) => {
                        HubAction::Account { address, change }
                    }
                    Some(HubCommand::Notice { text, clear }) => HubAction::Notice { text, clear },
                    Some(HubCommand::Status { json }) => HubAction::Status { json },
                    Some(HubCommand::Log { library, limit }) => HubAction::Log { library, limit },
                    Some(HubCommand::Invite) => HubAction::Invite,
                    Some(HubCommand::Registration { change }) => HubAction::Registration { change },
                    Some(HubCommand::Mail { change }) => HubAction::Mail { change },
                    Some(HubCommand::Deny { change }) => HubAction::Deny { change },
                    Some(HubCommand::Peers { change }) => HubAction::Peers { change },
                    Some(HubCommand::Probation { library, change }) => {
                        HubAction::Probation { library, change }
                    }
                    Some(HubCommand::Check { url }) => HubAction::Check { url },
                    Some(HubCommand::Reload) => HubAction::Reload,
                    Some(HubCommand::Limits) => HubAction::Limits,
                    Some(HubCommand::DeleteLibrary {
                        library,
                        reason,
                        now,
                    }) => HubAction::DeleteLibrary {
                        library,
                        reason,
                        now,
                    },
                    Some(HubCommand::Quota {
                        library,
                        max_bytes,
                        max_publications,
                        reason,
                    }) => HubAction::Quota {
                        library,
                        max_bytes,
                        max_publications,
                        reason,
                    },
                };
                Invocation {
                    mode: Mode::Hub(action),
                    explicit_path: args.data.is_some(),
                    path: args.data.unwrap_or_else(current_dir),
                    overrides: ConfigOverrides::default(),
                }
            }
            None => Invocation {
                mode: Mode::Serve {
                    scan: !self.serve.no_scan,
                },
                explicit_path: self.serve.path.is_some(),
                path: self.serve.path.unwrap_or_else(current_dir),
                overrides: ConfigOverrides {
                    port: self.serve.port,
                    bind: self.serve.bind,
                },
            },
        }
    }
}

/// The default log filter: warnings from dependencies, info from shelfgauge.
const DEFAULT_LOG_FILTER: &str = "warn,shelfgauge=info";

/// The `tracing` filter directives for `-v` count `verbose` and the `RUST_LOG` value.
///
/// `-v` flags take precedence over `RUST_LOG`; without either, [`DEFAULT_LOG_FILTER`].
pub fn log_filter(verbose: u8, rust_log: Option<&str>) -> String {
    match verbose {
        0 => match rust_log.map(str::trim) {
            Some(env) if !env.is_empty() => env.to_owned(),
            _ => DEFAULT_LOG_FILTER.to_owned(),
        },
        1 => "warn,shelfgauge=debug".to_owned(),
        _ => "info,shelfgauge=trace".to_owned(),
    }
}

/// The logging options for verbosity `verbose` (see [`Cli::log_level`]), `format`, the
/// `RUST_LOG` value and whether stderr gets colours.
///
/// At trace level every closed span also logs its duration.
pub fn log_options(
    verbose: u8,
    format: LogFormat,
    rust_log: Option<&str>,
    ansi: bool,
) -> LogOptions {
    LogOptions {
        filter: log_filter(verbose, rust_log),
        format,
        ansi: ansi && format == LogFormat::Text,
        span_timings: verbose >= 2,
    }
}

/// Initializes logging to stderr and sends panics to the log.
pub fn init_logging(verbose: u8, format: LogFormat) {
    use std::io::IsTerminal;
    use tracing_subscriber::util::SubscriberInitExt;

    let rust_log = std::env::var("RUST_LOG").ok();
    let ansi = logging::use_ansi(
        std::io::stderr().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    );
    let mut options = log_options(verbose, format, rust_log.as_deref(), ansi);
    let dispatch = logging::dispatch(&options, std::io::stderr).unwrap_or_else(|e| {
        eprintln!(
            "warning: ignoring invalid RUST_LOG value {:?}: {e}",
            options.filter
        );
        options.filter = DEFAULT_LOG_FILTER.to_owned();
        logging::dispatch(&options, std::io::stderr).expect("the default filter is valid")
    });
    dispatch.init();
    logging::install_panic_hook();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Invocation, clap::Error> {
        let argv = std::iter::once("shelfgauge").chain(args.iter().copied());
        Cli::try_parse_from(argv).map(Cli::invocation)
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn version_flag_prints_program_version() {
        let err = Cli::try_parse_from(["shelfgauge", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert_eq!(
            err.to_string(),
            format!("shelfgauge {}\n", shelfgauge::VERSION)
        );
    }

    #[test]
    fn help_lists_annotations_export() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("annotations export"), "{help}");
    }

    #[test]
    fn no_arguments_serves_current_directory_with_scan() {
        assert_eq!(
            parse(&[]).unwrap(),
            Invocation {
                mode: Mode::Serve { scan: true },
                path: PathBuf::from("."),
                explicit_path: false,
                overrides: ConfigOverrides::default(),
            }
        );
    }

    #[test]
    fn serve_flags_become_overrides() {
        let inv = parse(&["books", "--port", "9000", "--bind", "::1", "--no-scan"]).unwrap();
        assert_eq!(inv.mode, Mode::Serve { scan: false });
        assert_eq!(inv.path, PathBuf::from("books"));
        assert_eq!(inv.overrides.port, Some(9000));
        assert_eq!(inv.overrides.bind, Some("::1".parse().unwrap()));
    }

    #[test]
    fn scan_subcommand_takes_optional_path() {
        assert_eq!(parse(&["scan"]).unwrap().mode, Mode::Scan);
        assert_eq!(parse(&["scan"]).unwrap().path, PathBuf::from("."));
        assert!(!parse(&["scan"]).unwrap().explicit_path);
        assert!(parse(&["scan", "."]).unwrap().explicit_path);
        assert!(parse(&["."]).unwrap().explicit_path);
        assert!(!parse(&["-v"]).unwrap().explicit_path);
        assert_eq!(
            parse(&["scan", "books"]).unwrap().path,
            PathBuf::from("books")
        );
    }

    #[test]
    fn only_a_restore_may_make_a_library() {
        let inv = parse(&[
            "recovery",
            "restore",
            "https://hub.example.org",
            "home",
            "lib",
        ])
        .unwrap();
        assert_eq!(
            inv.mode,
            Mode::Recovery(RecoveryAction::Restore {
                hub: "https://hub.example.org".to_owned(),
                handle: "home".to_owned()
            })
        );
        assert!(inv.explicit_path);
        assert_eq!(inv.path, PathBuf::from("lib"));
        assert!(
            !parse(&["recovery", "restore", "h", "home"])
                .unwrap()
                .explicit_path
        );
        let inv = parse(&["recovery", "code", "lib", "--yes"]).unwrap();
        assert_eq!(inv.mode, Mode::Recovery(RecoveryAction::Code { yes: true }));
        assert!(!inv.explicit_path);
        for command in ["status", "cancel", "forget"] {
            assert!(!parse(&["recovery", command, "lib"]).unwrap().explicit_path);
        }
        assert!(
            parse(&["recovery", "restore", "h"]).is_err(),
            "the handle is needed"
        );
    }

    #[test]
    fn annotations_export_never_creates_a_library() {
        let inv = parse(&["annotations", "export", "books"]).unwrap();
        assert_eq!(inv.mode, Mode::ExportAnnotations { profile: None });
        assert_eq!(inv.path, PathBuf::from("books"));
        assert!(!inv.explicit_path, "only an existing library is exported");
        assert_eq!(
            parse(&["annotations", "export"]).unwrap().path,
            PathBuf::from(".")
        );
        assert!(parse(&["annotations"]).is_err());
        assert_eq!(
            parse(&["annotations", "export", "--profile", "Anna"])
                .unwrap()
                .mode,
            Mode::ExportAnnotations {
                profile: Some("Anna".into())
            }
        );
    }

    #[test]
    fn profiles_subcommands() {
        let inv = parse(&["profiles", "list", "books"]).unwrap();
        assert_eq!(inv.mode, Mode::Profiles(ProfilesAction::List));
        assert_eq!(inv.path, PathBuf::from("books"));
        assert!(!inv.explicit_path, "never creates a library");
        assert_eq!(
            parse(&["profiles", "add", "Anna", "--admin"]).unwrap().mode,
            Mode::Profiles(ProfilesAction::Add {
                name: "Anna".into(),
                admin: true
            })
        );
        let inv = parse(&["profiles", "remove", "Anna", "books", "--yes"]).unwrap();
        assert_eq!(
            inv.mode,
            Mode::Profiles(ProfilesAction::Remove {
                name: "Anna".into(),
                yes: true
            })
        );
        assert_eq!(inv.path, PathBuf::from("books"));
        assert_eq!(
            parse(&["profiles", "reset-pin", "Me"]).unwrap().mode,
            Mode::Profiles(ProfilesAction::ResetPin { name: "Me".into() })
        );
        assert_eq!(
            parse(&["profiles", "set-password", "Me"]).unwrap().mode,
            Mode::Profiles(ProfilesAction::SetPassword { name: "Me".into() })
        );
        assert_eq!(
            parse(&["profiles", "remove-password", "Me"]).unwrap().mode,
            Mode::Profiles(ProfilesAction::RemovePassword { name: "Me".into() })
        );
        assert!(parse(&["profiles", "add"]).is_err());
    }

    #[test]
    fn mail_commands_parse() {
        let mode = |args: &[&str]| parse(args).unwrap().mode;
        assert_eq!(
            mode(&["hub", "mail"]),
            Mode::Hub(HubAction::Mail { change: None })
        );
        assert_eq!(
            mode(&["hub", "mail", "pause", "--for", "30m", "--reason", "spam"]),
            Mode::Hub(HubAction::Mail {
                change: Some(MailCommand::Pause {
                    duration: 1800,
                    reason: "spam".into()
                })
            })
        );
        assert_eq!(
            mode(&["hub", "mail", "resume", "--reason", "quiet"]),
            Mode::Hub(HubAction::Mail {
                change: Some(MailCommand::Resume {
                    reason: "quiet".into()
                })
            })
        );
        assert!(
            parse(&["hub", "mail", "pause", "--for", "1h"]).is_err(),
            "a reason is needed"
        );
    }

    #[test]
    fn registration_commands_parse() {
        let mode = |args: &[&str]| parse(args).unwrap().mode;
        assert_eq!(
            mode(&["hub", "registration"]),
            Mode::Hub(HubAction::Registration { change: None })
        );
        assert_eq!(
            mode(&[
                "hub",
                "registration",
                "pause",
                "--for",
                "2h",
                "--reason",
                "x"
            ]),
            Mode::Hub(HubAction::Registration {
                change: Some(RegistrationCommand::Pause {
                    duration: 7200,
                    reason: "x".into()
                })
            })
        );
        assert!(
            parse(&[
                "hub",
                "registration",
                "pause",
                "--for",
                "2w",
                "--reason",
                "x"
            ])
            .is_err()
        );
        assert!(
            parse(&["hub", "registration", "closed"]).is_err(),
            "a reason is needed"
        );
        assert_eq!(
            mode(&[
                "hub",
                "peers",
                "forget-key",
                "one.example",
                "--reason",
                "moved"
            ]),
            Mode::Hub(HubAction::Peers {
                change: Some(PeersCommand::ForgetKey {
                    hub: "one.example".into(),
                    reason: "moved".into(),
                }),
            })
        );
        assert_eq!(
            mode(&["hub", "peers"]),
            Mode::Hub(HubAction::Peers { change: None })
        );
        assert_eq!(
            mode(&["hub", "deny", "add", "192.0.2.0/24", "--reason", "spam"]),
            Mode::Hub(HubAction::Deny {
                change: Some(DenyCommand::Add {
                    network: "192.0.2.0/24".into(),
                    reason: "spam".into()
                })
            })
        );
        assert_eq!(
            mode(&[
                "hub",
                "probation",
                "3",
                "extend",
                "--days",
                "7",
                "--reason",
                "x"
            ]),
            Mode::Hub(HubAction::Probation {
                library: 3,
                change: ProbationCommand::Extend {
                    days: 7,
                    reason: "x".into()
                }
            })
        );
        assert_eq!(
            mode(&["hub", "library", "3", "establish", "--reason", "known"]),
            Mode::Hub(HubAction::Library {
                library: 3,
                change: Some(StateCommand::Establish {
                    reason: "known".into()
                })
            })
        );
        assert_eq!(parse_duration("90s"), Ok(90));
        assert_eq!(parse_duration("1d"), Ok(86_400));
        assert!(parse_duration("0m").is_err());
        assert!(parse_duration("h").is_err());
    }

    #[test]
    fn hub_subcommands_take_the_data_directory() {
        let inv = parse(&["hub", "--data", "/srv/hub"]).unwrap();
        assert_eq!(inv.mode, Mode::Hub(HubAction::Serve));
        assert_eq!(inv.path, PathBuf::from("/srv/hub"));
        assert!(inv.explicit_path);
        let inv = parse(&["hub"]).unwrap();
        assert_eq!(inv.path, PathBuf::from("."));
        assert!(!inv.explicit_path, "only an existing hub is served");
        let inv = parse(&["hub", "takedown", "ab12", "--data", "d", "--reason", "x"]).unwrap();
        assert_eq!(
            inv.mode,
            Mode::Hub(HubAction::Takedown {
                id: "ab12".into(),
                reason: "x".into()
            })
        );
        assert!(
            parse(&["hub", "takedown", "ab12"]).is_err(),
            "a takedown needs a reason"
        );
        assert_eq!(
            parse(&["hub", "status", "--json"]).unwrap().mode,
            Mode::Hub(HubAction::Status { json: true })
        );
        assert_eq!(
            parse(&["hub", "library", "3"]).unwrap().mode,
            Mode::Hub(HubAction::Library {
                library: 3,
                change: None
            })
        );
        assert_eq!(
            parse(&["hub", "library", "3", "suspend", "--reason", "spam"])
                .unwrap()
                .mode,
            Mode::Hub(HubAction::Library {
                library: 3,
                change: Some(StateCommand::Suspend {
                    reason: "spam".into()
                })
            })
        );
        assert!(
            parse(&["hub", "library", "3", "suspend"]).is_err(),
            "a reason"
        );
        assert_eq!(
            parse(&[
                "hub",
                "account",
                "olga.smiths",
                "delete",
                "--reason",
                "x",
                "--now"
            ])
            .unwrap()
            .mode,
            Mode::Hub(HubAction::Account {
                address: "olga.smiths".into(),
                change: Some(AccountCommand::Delete {
                    reason: "x".into(),
                    now: true
                })
            })
        );
        assert_eq!(
            parse(&["hub", "notice", "--clear"]).unwrap().mode,
            Mode::Hub(HubAction::Notice {
                text: None,
                clear: true
            })
        );
        assert_eq!(
            parse(&["hub", "log", "--library", "3"]).unwrap().mode,
            Mode::Hub(HubAction::Log {
                library: Some(3),
                limit: 50
            })
        );
        assert_eq!(inv.path, PathBuf::from("d"));
        assert_eq!(
            parse(&["hub", "--data", "d", "libraries"]).unwrap().mode,
            Mode::Hub(HubAction::Libraries)
        );
        assert_eq!(
            parse(&["hub", "invite"]).unwrap().mode,
            Mode::Hub(HubAction::Invite)
        );
        assert!(parse(&["hub", "takedown"]).is_err());
        assert_eq!(
            parse(&["hub", "check", "https://hub.example.org"])
                .unwrap()
                .mode,
            Mode::Hub(HubAction::Check {
                url: Some("https://hub.example.org".into())
            })
        );
        let inv = parse(&["hub", "check", "--data", "/srv/hub"]).unwrap();
        assert_eq!(inv.mode, Mode::Hub(HubAction::Check { url: None }));
        assert_eq!(inv.path, PathBuf::from("/srv/hub"));
        assert_eq!(
            parse(&["hub", "reload"]).unwrap().mode,
            Mode::Hub(HubAction::Reload)
        );
        assert_eq!(
            parse(&["hub", "limits"]).unwrap().mode,
            Mode::Hub(HubAction::Limits)
        );
        assert_eq!(
            parse(&["hub", "delete-library", "7", "--reason", "spam"])
                .unwrap()
                .mode,
            Mode::Hub(HubAction::DeleteLibrary {
                library: 7,
                reason: "spam".into(),
                now: false
            })
        );

        assert!(parse(&["hub", "accounts"]).is_err());
        assert_eq!(
            parse(&[
                "hub",
                "quota",
                "7",
                "--max-bytes",
                "2GiB",
                "--max-publications",
                "default"
            ])
            .unwrap()
            .mode,
            Mode::Hub(HubAction::Quota {
                library: 7,
                max_bytes: Some(QuotaValue::Limit(2 << 30)),
                max_publications: Some(QuotaValue::Default),
                reason: None,
            })
        );
        assert!(parse(&["hub", "quota", "7", "--max-bytes", "2GB"]).is_err());
        assert!(parse(&["hub", "quota", "7", "--max-publications", "-1"]).is_err());
        assert!(parse(&["hub", "quota", "7", "--max-devices", "1"]).is_err());
        assert_eq!(
            Cli::try_parse_from(["shelfgauge", "hub", "--log-format", "json"])
                .unwrap()
                .log_format,
            LogFormatArg::Json
        );
    }

    #[test]
    fn errors_never_creates_a_library() {
        let inv = parse(&["errors", "books"]).unwrap();
        assert_eq!(inv.mode, Mode::Errors);
        assert_eq!(inv.path, PathBuf::from("books"));
        assert!(!inv.explicit_path, "only an existing library is reported");
        assert_eq!(parse(&["errors"]).unwrap().path, PathBuf::from("."));
    }

    #[test]
    fn verbose_is_global_and_counted() {
        assert_eq!(
            Cli::try_parse_from(["shelfgauge", "-vv"]).unwrap().verbose,
            2
        );
        assert_eq!(
            Cli::try_parse_from(["shelfgauge", "scan", "-v"])
                .unwrap()
                .verbose,
            1
        );
    }

    #[test]
    fn trace_flag_is_global_and_equals_two_verbose() {
        let level = |args: &[&str]| {
            let mut argv = vec!["shelfgauge"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).unwrap().log_level()
        };
        assert_eq!(level(&[]), 0);
        assert_eq!(level(&["-v"]), 1);
        assert_eq!(level(&["--verbose"]), 1);
        assert_eq!(level(&["-vv"]), 2);
        assert_eq!(level(&["--trace"]), 2);
        assert_eq!(level(&["-v", "--trace"]), 2);
        assert_eq!(level(&["scan", "--trace"]), 2);
        assert_eq!(
            log_filter(level(&["--trace"]), None),
            log_filter(level(&["-vv"]), None)
        );
    }

    #[test]
    fn serve_flags_are_rejected_with_scan() {
        assert!(parse(&["scan", "--port", "9000"]).is_err());
        assert!(parse(&["scan", "--no-scan"]).is_err());
    }

    #[test]
    fn scan_after_serve_flags_is_a_path() {
        // Once a serve flag is given, `scan` is no longer a subcommand but the PATH.
        let inv = parse(&["--port", "9000", "scan"]).unwrap();
        assert_eq!(inv.mode, Mode::Serve { scan: true });
        assert_eq!(inv.path, PathBuf::from("scan"));
    }

    #[test]
    fn invalid_ports_and_addresses_are_rejected() {
        for args in [
            &["--port", "0"][..],
            &["--port", "65536"],
            &["--port", "x"],
            &["--bind", "localhost"],
        ] {
            let err = parse(args).unwrap_err();
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{args:?}"
            );
        }
    }

    #[test]
    fn log_format_is_global_and_defaults_to_text() {
        let format = |args: &[&str]| {
            let argv = std::iter::once("shelfgauge").chain(args.iter().copied());
            Cli::try_parse_from(argv).map(|cli| LogFormat::from(cli.log_format))
        };
        assert_eq!(format(&[]).unwrap(), LogFormat::Text);
        assert_eq!(format(&["--log-format", "json"]).unwrap(), LogFormat::Json);
        assert_eq!(
            format(&["scan", "--log-format", "text"]).unwrap(),
            LogFormat::Text
        );
        assert_eq!(
            format(&["errors", "--log-format=json", "-v"]).unwrap(),
            LogFormat::Json
        );
        assert_eq!(
            format(&["--log-format", "xml"]).unwrap_err().kind(),
            clap::error::ErrorKind::InvalidValue
        );
    }

    #[test]
    fn log_options_combine_format_level_and_colours() {
        let text = log_options(0, LogFormat::Text, Some("debug"), true);
        assert_eq!(text.filter, "debug", "RUST_LOG without -v");
        assert!(text.ansi);
        assert!(!text.span_timings);
        let json = log_options(1, LogFormat::Json, Some("debug"), true);
        assert_eq!(
            json.filter, "warn,shelfgauge=debug",
            "-v overrides RUST_LOG"
        );
        assert!(!json.ansi, "JSON never has colours");
        assert!(!json.span_timings);
        let trace = log_options(2, LogFormat::Text, None, false);
        assert!(!trace.ansi);
        assert!(trace.span_timings, "span timings at trace level");
    }

    #[test]
    fn log_filter_precedence() {
        assert_eq!(log_filter(0, None), DEFAULT_LOG_FILTER);
        assert_eq!(log_filter(0, Some("  ")), DEFAULT_LOG_FILTER);
        assert_eq!(log_filter(0, Some("shelfgauge=trace")), "shelfgauge=trace");
        assert_eq!(log_filter(1, Some("error")), "warn,shelfgauge=debug");
        assert_eq!(log_filter(2, None), "info,shelfgauge=trace");
        assert_eq!(log_filter(5, None), "info,shelfgauge=trace");
    }
}
