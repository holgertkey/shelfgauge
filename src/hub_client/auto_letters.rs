//! Automatic letters (V3 Phase 55, concept 3.4, decision 13): letters the library
//! writes on events from templates its admin edits, while it is on.
//!
//! - **The state goes without them:** a grant, a receipt or a refusal is a sealed
//!   record of its own ([`super::access`], [`super::sharing`]); a letter is the human
//!   text beside it. A template switched off or emptied sends nothing and nothing else
//!   changes; a letter the hub refuses never holds an answer up.
//! - **The templates** ([`Event`], [`template`]): the defaults are in this file, the
//!   admin's changes in `letter_templates`. Plain text with placeholders ([`render`]),
//!   filled in one pass, so a value that looks like a placeholder stays as it is; a
//!   line whose placeholder has no value is left out. Each event takes only its own
//!   placeholders: `{window}` (when a home computer is on) only those written to people
//!   with access (S7).
//! - **Sending** ([`queue`]): a row of the library's **Sent** (`hub_letters` with its
//!   `event`), marked automatic, that [`super::letters`] seals and sends in the round.
//!   One letter per person, event and reference (`hub_auto`: a request, a date). The
//!   hub takes it only for a person who wrote to the library or whose reply token the
//!   library holds, so **Declined** and **Access removed** go out before that token is
//!   released.
//! - **No loops:** only events queue a letter; nothing a letter to the library says,
//!   automatic or not, ever does.
//!
//! **Invite** and **Password reset** are texts for a messenger, shown with the link
//! ([`Event::is_letter`] is false), never sent by the library.
//!
//! Never logged: names, addresses, texts, titles.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use shelfgauge_core::catalog::{ContactWindow, HOURS_PER_WEEK};

use super::letters::{MAX_REPLY_BYTES, MAX_REPLY_CHARS};
use super::store::HubLibrary;
use crate::config::HubConfig;
use crate::hub::AccountId;
use crate::storage::StorageError;

/// The longest template, in characters.
pub const MAX_TEMPLATE_CHARS: usize = 3000;

/// The longest value put in a placeholder, in characters.
const MAX_VALUE_CHARS: usize = 200;

/// Days a handled event is remembered: longer than a request waits on any hub.
pub const HANDLED_KEEP_DAYS: i64 = 400;

/// What the library writes about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// A request for the catalog arrived.
    RequestReceived,
    /// The admin asks who the person is before deciding (a button on the request).
    TellMore,
    /// Access to the catalog was granted.
    Granted,
    /// The request was declined (never for a block).
    Declined,
    /// Access was removed by the admin.
    Removed,
    /// A copy of a book asked for was sent.
    BookSent,
    /// A book asked for cannot be shared.
    CannotShare,
    /// The library is off until a date: the admin's button, to everyone with access.
    Break,
    /// The library closes: the admin's button, to everyone with access.
    Closing,
    /// The text for a messenger beside an invite link.
    Invite,
    /// The text for a messenger beside a password reset link.
    PasswordReset,
}

/// Placeholders every event takes.
const COMMON: [&str; 4] = ["name", "library", "address", "admin"];

impl Event {
    /// Every event, in the order the editor shows them.
    pub const ALL: [Event; 11] = [
        Self::RequestReceived,
        Self::TellMore,
        Self::Granted,
        Self::Declined,
        Self::Removed,
        Self::BookSent,
        Self::CannotShare,
        Self::Break,
        Self::Closing,
        Self::Invite,
        Self::PasswordReset,
    ];

    /// The event's name in the database and in forms.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequestReceived => "request-received",
            Self::TellMore => "tell-more",
            Self::Granted => "granted",
            Self::Declined => "declined",
            Self::Removed => "removed",
            Self::BookSent => "book-sent",
            Self::CannotShare => "cannot-share",
            Self::Break => "break",
            Self::Closing => "closing",
            Self::Invite => "invite",
            Self::PasswordReset => "password-reset",
        }
    }

    /// The event named `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == name)
    }

    /// The event's title on the pages.
    pub fn title(self) -> &'static str {
        match self {
            Self::RequestReceived => "Request received",
            Self::TellMore => "Tell us more",
            Self::Granted => "Access granted",
            Self::Declined => "Declined",
            Self::Removed => "Access removed",
            Self::BookSent => "Book sent",
            Self::CannotShare => "Cannot share",
            Self::Break => "Break",
            Self::Closing => "Closing",
            Self::Invite => "Invite",
            Self::PasswordReset => "Password reset",
        }
    }

    /// When it is written, for the editor.
    pub fn when(self) -> &'static str {
        match self {
            Self::RequestReceived => "Someone of another library asks for the catalog.",
            Self::TellMore => {
                "You press Tell us more on a request. The request keeps waiting for your decision."
            }
            Self::Granted => "You allow a request.",
            Self::Declined => "You decline a request. Block writes nothing.",
            Self::Removed => "You remove someone’s access.",
            Self::BookSent => "A copy of a book someone asked for is on the hub for them.",
            Self::CannotShare => "A book someone asked for cannot be shared.",
            Self::Break => "You send it below to everyone with access.",
            Self::Closing => {
                "You send it below to everyone with access. It only writes to them: nothing is deleted."
            }
            Self::Invite => {
                "Not a letter: the text to copy into a messenger, shown with an invite link."
            }
            Self::PasswordReset => {
                "Not a letter: the text to copy into a messenger, shown with a password reset link."
            }
        }
    }

    /// The placeholders the event takes, without braces.
    pub fn placeholders(self) -> Vec<&'static str> {
        let own: &[&str] = match self {
            Self::Granted => &["window"],
            Self::BookSent => &["window", "book", "until"],
            Self::CannotShare => &["window", "book", "reason"],
            Self::Break => &["window", "until"],
            _ => &[],
        };
        COMMON.iter().chain(own).copied().collect()
    }

    /// Whether the library sends it (the others are texts for a messenger).
    pub fn is_letter(self) -> bool {
        !matches!(self, Self::Invite | Self::PasswordReset)
    }

    /// Whether the admin sends it to everyone with access.
    pub fn is_broadcast(self) -> bool {
        matches!(self, Self::Break | Self::Closing)
    }

    /// Whether it is on before the admin says otherwise.
    pub fn default_on(self) -> bool {
        self != Self::Removed
    }

    /// The default template.
    pub fn default_text(self) -> &'static str {
        match self {
            Self::RequestReceived => {
                "Hello {name},\n\n\
                 {library} has your request for its catalog. A person reads it and decides, \
                 so the answer may take a few days.\n\n\
                 {library}"
            }
            Self::TellMore => {
                "Hello {name},\n\n\
                 Thank you for your interest in {library}. Before we decide, could you tell \
                 us a little more: who you are, and how you know about us? Just reply to \
                 this letter.\n\n\
                 {library}"
            }
            Self::Granted => {
                "Hello {name},\n\n\
                 Welcome! You can now open the catalog of {library}: look for it under \
                 Explore.\n\
                 Our computer is on {window}.\n\n\
                 If you have a question, reply to this letter.\n\n\
                 {library}"
            }
            Self::Declined => {
                "Hello {name},\n\n\
                 Thank you for asking. {library} cannot give you access to its catalog.\n\n\
                 {library}"
            }
            Self::Removed => {
                "Hello {name},\n\n\
                 Your access to the catalog of {library} has ended. The books already on \
                 your devices stay there.\n\n\
                 {library}"
            }
            Self::BookSent => {
                "Hello {name},\n\n\
                 {library} sent you {book}.\n\
                 The copy stays on the hub until {until}: open it before then, and it stays \
                 on your device.\n\n\
                 Happy reading!\n\
                 {library}"
            }
            Self::CannotShare => {
                "Hello {name},\n\n\
                 {library} cannot share {book}: {reason}.\n\n\
                 {library}"
            }
            Self::Break => {
                "Hello {name},\n\n\
                 {library} is off until {until}. Requests and letters wait until then; its \
                 catalog stays open.\n\n\
                 {library}"
            }
            Self::Closing => {
                "Hello {name},\n\n\
                 {library} is closing. Thank you for reading with us. The books already on \
                 your devices stay there.\n\n\
                 {library}"
            }
            Self::Invite => {
                "You are invited to read the books of {library} on your phone or computer. \
                 Open this link and choose your name and password. The link works once and \
                 is only for you:"
            }
            Self::PasswordReset => {
                "Here is your link to set a new password for {library}. Your books and notes \
                 stay as they are. The link works once and is only for you:"
            }
        }
    }
}

/// A template as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    /// Whether the letter is written.
    pub enabled: bool,
    /// The text with its placeholders.
    pub text: String,
    /// Whether the text is the admin's, not the default one.
    pub changed: bool,
}

/// The template of `event`.
pub fn template(conn: &Connection, event: Event) -> Result<Template, StorageError> {
    let row: Option<(bool, Option<String>)> = conn
        .query_row(
            "SELECT enabled, text FROM letter_templates WHERE event = ?1",
            [event.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (enabled, text) = row.unwrap_or((event.default_on(), None));
    Ok(Template {
        // The admin's button is the switch of a letter to everyone.
        enabled: enabled || event.is_broadcast(),
        changed: text.is_some(),
        text: text.unwrap_or_else(|| event.default_text().to_owned()),
    })
}

/// Why a template cannot be saved.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// Longer than [`MAX_TEMPLATE_CHARS`].
    #[error("A template has at most {MAX_TEMPLATE_CHARS} characters.")]
    TooLong,
    /// A placeholder of other events, or of none.
    #[error("{{{0}}} cannot be used in this text.")]
    Placeholder(String),
    /// The database failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// Saves the template of `event`: `text` equal to the default one is kept as the
/// default (so it follows a later version's).
pub fn save(
    conn: &Connection,
    event: Event,
    enabled: bool,
    text: &str,
) -> Result<(), TemplateError> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim();
    if text.chars().count() > MAX_TEMPLATE_CHARS {
        return Err(TemplateError::TooLong);
    }
    let allowed = event.placeholders();
    for part in parts(text) {
        if let Part::Placeholder(name) = part
            && !allowed.contains(&name)
        {
            return Err(TemplateError::Placeholder(name.to_owned()));
        }
    }
    let own = (text != event.default_text()).then_some(text);
    conn.execute(
        "INSERT INTO letter_templates (event, enabled, text) VALUES (?1, ?2, ?3)
         ON CONFLICT (event) DO UPDATE SET enabled = excluded.enabled, text = excluded.text",
        params![event.as_str(), enabled, own],
    )
    .map_err(StorageError::from)?;
    Ok(())
}

/// **Restore default:** the default text of `event`; the switch stays.
pub fn restore_default(conn: &Connection, event: Event) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE letter_templates SET text = NULL WHERE event = ?1",
        [event.as_str()],
    )?;
    Ok(())
}

/// The values of the placeholders; an empty one leaves its line out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Values {
    /// `{name}`: the recipient's name.
    pub name: String,
    /// `{library}`: the library's name.
    pub library: String,
    /// `{address}`: the library's full address.
    pub address: String,
    /// `{admin}`: the admin's name.
    pub admin: String,
    /// `{window}`: when the library is usually online.
    pub window: String,
    /// `{book}`: the book asked for.
    pub book: String,
    /// `{until}`: a date.
    pub until: String,
    /// `{reason}`: why a book cannot be shared.
    pub reason: String,
}

impl Values {
    fn get(&self, name: &str) -> Option<&str> {
        Some(match name {
            "name" => &self.name,
            "library" => &self.library,
            "address" => &self.address,
            "admin" => &self.admin,
            "window" => &self.window,
            "book" => &self.book,
            "until" => &self.until,
            "reason" => &self.reason,
            _ => return None,
        })
    }
}

/// A piece of a template.
enum Part<'a> {
    Text(&'a str),
    /// `{name}`: lower case letters between braces.
    Placeholder(&'a str),
}

/// The pieces of `text`, in order; braces around anything but lower case letters are
/// text.
fn parts(text: &str) -> Vec<Part<'_>> {
    let mut out = Vec::new();
    let mut rest = text;
    let mut from = 0;
    while let Some(open) = rest[from..].find('{').map(|i| from + i) {
        let inner = &rest[open + 1..];
        let len = inner.bytes().take_while(u8::is_ascii_lowercase).count();
        if len > 0 && inner[len..].starts_with('}') {
            out.push(Part::Text(&rest[..open]));
            out.push(Part::Placeholder(&inner[..len]));
            rest = &inner[len + 1..];
            from = 0;
        } else {
            from = open + 1;
        }
    }
    out.push(Part::Text(rest));
    out
}

/// `value` as plain text on one line, at most [`MAX_VALUE_CHARS`]: names and titles
/// come from other people and from book files.
fn plain(value: &str) -> String {
    let line: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    line.trim().chars().take(MAX_VALUE_CHARS).collect()
}

/// Fills `template` with `values` in one pass: a value is never read as a placeholder,
/// a line with an empty one is left out, an unknown one stays as written. At most what
/// a reply may hold ([`MAX_REPLY_CHARS`], [`MAX_REPLY_BYTES`]).
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::auto_letters::{render, Values};
///
/// let values = Values { name: "{library}".into(), library: "Smiths".into(), ..Values::default() };
/// assert_eq!(
///     render("Hello {name},\nwe are on {window}.\n{library}", &values),
///     "Hello {library},\nSmiths"
/// );
/// ```
pub fn render(template: &str, values: &Values) -> String {
    let mut lines = Vec::new();
    for line in template.lines() {
        let mut filled = String::new();
        let mut empty = false;
        for part in parts(line) {
            match part {
                Part::Text(text) => filled.push_str(text),
                Part::Placeholder(name) => match values.get(name).map(plain) {
                    Some(value) if value.is_empty() => empty = true,
                    Some(value) => filled.push_str(&value),
                    None => filled.push_str(&format!("{{{name}}}")),
                },
            }
        }
        if !empty {
            lines.push(filled);
        }
    }
    let mut text: String = lines
        .join("\n")
        .trim()
        .chars()
        .take(MAX_REPLY_CHARS)
        .collect();
    while text.len() > MAX_REPLY_BYTES {
        text.pop();
    }
    text
}

/// What every letter of a round says about the library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Library {
    /// Its name (its card's, or this instance's).
    pub name: String,
    /// Its full address, `handle@hub`.
    pub address: String,
    /// The first admin's name.
    pub admin: String,
    /// When it is usually online ([`window_text`]); empty when not known or not shown.
    pub window: String,
}

impl Library {
    /// `library` as its letters name it at `now`: `instance_name` when its card has no
    /// name, the window only with `[hub] show_online`.
    pub fn of(
        conn: &Connection,
        library: &HubLibrary,
        config: &HubConfig,
        now: i64,
    ) -> Result<Self, StorageError> {
        let card = super::library_keys::card_text(conn)?.name;
        let name = if card.trim().is_empty() {
            config.instance_name.trim()
        } else {
            card.trim()
        };
        let admin = crate::profiles::store::list(conn)?
            .into_iter()
            .find(|p| p.role == crate::profiles::Role::Admin)
            .map_or_else(String::new, |p| p.name);
        Ok(Self {
            name: name.to_owned(),
            address: format!("{}@{}", library.handle, library.hub_url.address_host()),
            admin,
            window: super::presence::window(conn, config, now)?
                .map_or_else(String::new, |w| window_text(&w)),
        })
    }

    /// The values every event has, for a recipient called `name`.
    pub fn values(&self, name: &str) -> Values {
        Values {
            name: name.to_owned(),
            library: self.name.clone(),
            address: self.address.clone(),
            admin: self.admin.clone(),
            window: self.window.clone(),
            ..Values::default()
        }
    }
}

/// The hours of the day, in UTC, in which the library is online on most days of the
/// week: "usually 17:00–21:00 UTC", "at any time"; empty when there are none.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::auto_letters::window_text;
/// use shelfgauge_core::catalog::ContactWindow;
///
/// let evenings = (0..7).flat_map(|d| [22, 23, 0].map(|h| d * 24 + h));
/// let window = ContactWindow::of_hours(evenings, false);
/// assert_eq!(window_text(&window), "usually 22:00–1:00 UTC");
/// assert_eq!(window_text(&ContactWindow::of_hours([5], false)), "");
/// ```
pub fn window_text(window: &ContactWindow) -> String {
    let days = HOURS_PER_WEEK / 24;
    let on: Vec<bool> = (0..24)
        .map(|h| 2 * (0..days).filter(|d| window.has(d * 24 + h)).count() > days)
        .collect();
    if window.always || on.iter().all(|h| *h) {
        return "at any time".to_owned();
    }
    let ranges: Vec<String> = (0..24)
        .filter(|h| on[*h] && !on[(h + 23) % 24])
        .map(|start| {
            let len = (0..24).take_while(|i| on[(start + i) % 24]).count();
            format!("{start}:00–{}:00", (start + len) % 24)
        })
        .collect();
    if ranges.is_empty() {
        String::new()
    } else {
        format!("usually {} UTC", ranges.join(", "))
    }
}

/// The date `iso` (`YYYY-MM-DD`) in words, "10 December 2026"; `None` when it is none.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::auto_letters::date_words;
///
/// assert_eq!(date_words("2026-12-10").as_deref(), Some("10 December 2026"));
/// assert_eq!(date_words("2026-13-10"), None);
/// assert_eq!(date_words("2027-02-29"), None);
/// ```
pub fn date_words(iso: &str) -> Option<String> {
    const MONTHS: [(&str, u32); 12] = [
        ("January", 31),
        ("February", 29),
        ("March", 31),
        ("April", 30),
        ("May", 31),
        ("June", 30),
        ("July", 31),
        ("August", 31),
        ("September", 30),
        ("October", 31),
        ("November", 30),
        ("December", 31),
    ];
    let bytes = iso.as_bytes();
    let shaped = bytes.len() == 10
        && (bytes.iter().enumerate()).all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    if !shaped {
        return None;
    }
    let year: u32 = iso[..4].parse().ok()?;
    let month: usize = iso[5..7].parse().ok()?;
    let day: u32 = iso[8..].parse().ok()?;
    let (name, days) = MONTHS.get(month.checked_sub(1)?)?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = if month == 2 && !leap { 28 } else { *days };
    (1..=days)
        .contains(&day)
        .then(|| format!("{day} {name} {year}"))
}

/// The day of `unix` (UTC) as `YYYY-MM-DD`.
pub fn iso_day(unix: i64) -> String {
    crate::hub::operator::time_text(unix)
        .split(' ')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Who a letter goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    /// The account (public id, or the network id of one of another hub).
    pub account: String,
    /// Its library, likewise.
    pub library: String,
    /// Its address, `name.handle`, or `name.handle@hub` of one of another hub.
    pub address: String,
    /// Its hub when it is another one, and its id there.
    pub elsewhere: Option<(String, AccountId)>,
    /// The name they gave.
    pub name: String,
}

/// The person `account` with a grant, as they gave their name.
pub fn granted(conn: &Connection, account: &str) -> Result<Option<Recipient>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT account, sender_library, address, name, hub, hub_account
             FROM hub_grants WHERE account = ?1",
            [account],
            recipient_row,
        )
        .optional()?)
}

fn recipient_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Recipient> {
    Ok(Recipient {
        account: r.get(0)?,
        library: r.get(1)?,
        address: r.get(2)?,
        name: r.get(3)?,
        elsewhere: super::elsewhere::of_row(r, 4)?,
    })
}

/// Everyone with access now.
fn everyone(conn: &Connection) -> Result<Vec<Recipient>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT account, sender_library, address, name, hub, hub_account FROM hub_grants
         WHERE state = 'granted' ORDER BY address, account",
    )?;
    let rows = stmt.query_map([], recipient_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How many people have access (who a [`broadcast`] would write to).
pub fn recipients(conn: &Connection) -> Result<usize, StorageError> {
    Ok(conn.query_row(
        "SELECT count(*) FROM hub_grants WHERE state = 'granted'",
        [],
        |r| r.get::<_, i64>(0),
    )? as usize)
}

/// Handles `event` about `reference` for `to`, once: writes its letter into the library's **Sent** to wait for the round, signed with the library's name, unless
/// its template is off or fills to nothing. Whether a letter was written. An event
/// without a letter is handled too, so a template switched on later writes nothing about
/// the past; a letter to everyone with an empty text is not (the admin sends it again).
/// Call it in the transaction of the change it tells about.
pub fn queue(
    conn: &Connection,
    library: &Library,
    event: Event,
    reference: &str,
    to: &Recipient,
    values: &Values,
    now: i64,
) -> Result<bool, StorageError> {
    let template = template(conn, event)?;
    let text = if template.enabled && event.is_letter() {
        render(&template.text, values)
    } else {
        String::new()
    };
    if text.is_empty() && event.is_broadcast() {
        return Ok(false);
    }
    let new = conn.execute(
        "INSERT OR IGNORE INTO hub_auto (correspondent, event, ref, at) VALUES (?1, ?2, ?3, ?4)",
        params![to.account, event.as_str(), reference, now],
    )? > 0;
    if !new || text.is_empty() {
        return Ok(false);
    }
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| StorageError::Random(e.to_string()))?;
    let signed: String = (library.name.chars())
        .take(shelfgauge_core::mail::MAX_NAME_CHARS)
        .collect();
    conn.execute(
        "INSERT INTO hub_letters (direction, letter_id, correspondent, library, address, name,
           text, at, event, to_name, hub, hub_account)
         VALUES ('out', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            URL_SAFE_NO_PAD.encode(id),
            to.account,
            to.library,
            to.address,
            signed,
            text,
            now,
            event.as_str(),
            to.name,
            to.elsewhere.as_ref().map(|(hub, _)| hub),
            to.elsewhere.as_ref().map(|(_, id)| id.to_string()),
        ],
    )?;
    Ok(true)
}

/// Forgets events handled more than [`HANDLED_KEEP_DAYS`] before `now`.
pub fn sweep(conn: &Connection, now: i64) -> Result<(), StorageError> {
    conn.execute(
        "DELETE FROM hub_auto WHERE at <= ?1",
        [now - HANDLED_KEEP_DAYS * 86_400],
    )?;
    Ok(())
}

/// When **Tell us more** was asked about the request `record_id` of `account`.
pub fn asked_more(
    conn: &Connection,
    account: &AccountId,
    record_id: &str,
) -> Result<Option<i64>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT at FROM hub_auto WHERE correspondent = ?1 AND event = ?2 AND ref = ?3",
            params![account.to_string(), Event::TellMore.as_str(), record_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// **Tell us more** to the writer of the waiting request `record_id` (undecided):
/// whether a letter was written. Nothing with the template off or empty.
pub fn ask_more(
    conn: &Connection,
    library: &Library,
    record_id: &str,
    now: i64,
) -> Result<bool, StorageError> {
    let template = template(conn, Event::TellMore)?;
    if !template.enabled || template.text.trim().is_empty() {
        return Ok(false);
    }
    let waiting = super::access::waiting(conn, now)?;
    let Some(request) =
        (waiting.into_iter()).find(|r| r.record_id == record_id && r.decision.is_none())
    else {
        return Ok(false);
    };
    let (sender_library, elsewhere) = conn.query_row(
        "SELECT sender_library, hub, hub_account FROM hub_mailbox WHERE record_id = ?1",
        [record_id],
        |r| Ok((r.get(0)?, super::elsewhere::of_row(r, 1)?)),
    )?;
    let to = Recipient {
        account: request.account.to_string(),
        library: sender_library,
        address: request.address,
        elsewhere,
        name: request.name,
    };
    let tx = conn.unchecked_transaction()?;
    let values = library.values(&to.name);
    let written = queue(&tx, library, Event::TellMore, record_id, &to, &values, now)?;
    tx.commit()?;
    Ok(written)
}

/// Writes **Break** (with `until`, `YYYY-MM-DD`) or **Closing** (`until` `None`) to
/// everyone with access; how many letters wait now. The same date, or Closing on the
/// same day, writes to nobody twice.
pub fn broadcast(
    conn: &Connection,
    library: &Library,
    event: Event,
    until: Option<&str>,
    now: i64,
) -> Result<usize, StorageError> {
    let reference = until.map_or_else(|| iso_day(now), str::to_owned);
    let tx = conn.unchecked_transaction()?;
    let mut written = 0;
    for to in everyone(&tx)? {
        let values = Values {
            until: until.and_then(date_words).unwrap_or_default(),
            ..library.values(&to.name)
        };
        if queue(&tx, library, event, &reference, &to, &values, now)? {
            written += 1;
        }
    }
    tx.commit()?;
    Ok(written)
}

/// Why a book cannot be shared, as `{reason}` says it, from the refusal's code
/// ([`shelfgauge_core::access::SHARE_REFUSALS`]).
pub fn reason_text(code: &str) -> &'static str {
    match code {
        "off" => "it does not share books now",
        "not-allowed" => "it has not allowed you books yet; ask its admin",
        "closed" => "the book is not shown to other libraries any more",
        "limit" => "you have had as many books today as it gives; ask again tomorrow",
        "drm" => "the book is protected by DRM and never leaves the library",
        "missing" => "it no longer has this book",
        "quota" => "its space on the hub is full",
        "too-large" => "the book is larger than the hub takes",
        _ => "something went wrong; ask again later",
    }
}

/// `{book}`: the title in quotes, or words for a book this library does not name (one
/// closed to other libraries since).
pub fn book_text(title: Option<&str>) -> String {
    match title.map(plain) {
        Some(title) if !title.is_empty() => format!("“{title}”"),
        _ => "the book you asked for".to_owned(),
    }
}

/// The messenger text of `event` ([`Event::Invite`], [`Event::PasswordReset`]) for a
/// person called `name`, with `link` at its end; `None` when it is off or empty.
pub fn messenger_text(
    conn: &Connection,
    library: &Library,
    event: Event,
    name: &str,
    link: &str,
) -> Result<Option<String>, StorageError> {
    let template = template(conn, event)?;
    if !template.enabled {
        return Ok(None);
    }
    let text = render(&template.text, &library.values(name));
    Ok((!text.is_empty()).then(|| format!("{text}\n\n{link}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::store::UserData;

    fn library() -> Library {
        Library {
            name: "Smiths".into(),
            address: "smiths@hub.example.org".into(),
            admin: "Holger".into(),
            window: "usually 17:00–21:00 UTC".into(),
        }
    }

    fn olga() -> Recipient {
        Recipient {
            account: "0123456789abcdef0123456789abcdef".into(),
            library: "fedcba9876543210fedcba9876543210".into(),
            address: "olga.brothers".into(),
            elsewhere: None,
            name: "Olga".into(),
        }
    }

    /// The default templates use only their own placeholders, fill without a rest, and
    /// say nothing of the window before access is granted (S7).
    #[test]
    fn the_defaults_are_valid_and_filled() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        for event in Event::ALL {
            assert_eq!(Event::from_name(event.as_str()), Some(event));
            save(&conn, event, true, event.default_text()).unwrap();
            assert!(!template(&conn, event).unwrap().changed, "{event:?}");
            let values = Values {
                book: book_text(Some("Emma")),
                until: "10 December 2026".into(),
                reason: reason_text("drm").into(),
                ..library().values("Olga")
            };
            let text = render(event.default_text(), &values);
            assert!(!text.contains('{') && !text.contains("  "), "{text}");
        }
        for event in [
            Event::RequestReceived,
            Event::TellMore,
            Event::Declined,
            Event::Removed,
        ] {
            let refused = save(&conn, event, true, "We are on {window}.");
            assert!(
                matches!(refused, Err(TemplateError::Placeholder(p)) if p == "window"),
                "{event:?}"
            );
        }
    }

    /// Values of other people are text: no second pass, no new lines, no endless title.
    #[test]
    fn values_are_plain_text() {
        let values = Values {
            name: "{admin}\nP.S. {library}".into(),
            book: book_text(Some(&"x".repeat(5000))),
            ..library().values("")
        };
        assert_eq!(
            render("Hello {name}!", &values),
            "Hello {admin} P.S. {library}!"
        );
        assert!(render("{book}", &values).chars().count() <= MAX_VALUE_CHARS);
        let many = "{book}".repeat(MAX_TEMPLATE_CHARS / 6);
        assert!(render(&many, &values).chars().count() <= MAX_REPLY_CHARS);
        let wide = Values {
            library: "ж".repeat(200),
            ..Values::default()
        };
        assert!(render(&"{library}".repeat(300), &wide).len() <= MAX_REPLY_BYTES);
        // Braces that are no placeholder stay, as does an unknown one.
        assert_eq!(render("{ } {Name} {x} {", &values), "{ } {Name} {x} {");
    }

    #[test]
    fn one_letter_per_person_event_and_reference() {
        let data = UserData::open_in_memory().unwrap();
        let conn = data.lock();
        let (library, to) = (library(), olga());
        let values = library.values(&to.name);
        let queue = |event, reference: &str| {
            super::queue(&conn, &library, event, reference, &to, &values, 100).unwrap()
        };
        assert!(queue(Event::RequestReceived, "r1"));
        assert!(!queue(Event::RequestReceived, "r1"));
        assert!(queue(Event::RequestReceived, "r2"));
        // Off by default; switched on later it does not write about what is past.
        assert!(!queue(Event::Removed, "r1"));
        save(&conn, Event::Removed, true, Event::Removed.default_text()).unwrap();
        assert!(!queue(Event::Removed, "r1"));
        assert!(queue(Event::Removed, "r2"));
        // An emptied template writes nothing; Restore default brings the text back.
        save(&conn, Event::Declined, true, "  ").unwrap();
        assert!(!queue(Event::Declined, "r1"));
        restore_default(&conn, Event::Declined).unwrap();
        assert!(queue(Event::Declined, "r2"));
    }
}
