//! Addresses in the network of libraries (V3 concept, section 3.1), checked alike by
//! the hub, the library and the hub's reader app (through `shelfgauge-wasm`).
//!
//! `@` separates the hub, as in e-mail: right of it stands the server one connects to
//! (a DNS name, optionally with a port); left of it what lives on that hub. A person
//! and their library are separated by a dot, smaller to larger as in DNS:
//!
//! | What | Full | Short, on one's own hub |
//! |---|---|---|
//! | Library | `smiths@hub.shelfgauge.org` | `@smiths` |
//! | Person | `olga.smiths@hub.shelfgauge.org` | `@olga.smiths` |
//! | Pattern | `*.smiths@hub.shelfgauge.org` | `*.smiths` |
//!
//! One's own address and anything passed on (links, QR codes) are shown in full; the
//! short form, with a leading `@` as a handle, only where the hub is plain from the
//! place (decided with the user 2026-11-23). Typing is forgiving: the leading `@` may be
//! left out or kept before a full address (`@olga.smiths@hub.shelfgauge.org`), and in
//! one's own library a name alone (`olga`) is read as that library's person.
//!
//! Names and handles follow one format, chosen for easy typing: ASCII `a–z`, `0–9`, `_`
//! and `-` (no dot, which separates them), 3 to 32 characters, the first and last a
//! letter or a digit; letters are compared in lower case and spaces at the ends are
//! trimmed. Other scripts belong in the display name, which goes with the address.

use std::fmt;

/// The fewest characters of a name or handle.
pub const MIN_LABEL_LEN: usize = 3;

/// The most characters of a name or handle.
pub const MAX_LABEL_LEN: usize = 32;

/// The most characters of a hub's name, its port included.
pub const MAX_HUB_LEN: usize = 253;

/// A name or handle in its stored form (trimmed, lower case), or `None` if it breaks
/// the format.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::normalize_label;
///
/// assert_eq!(normalize_label(" Olga_S ").as_deref(), Some("olga_s"));
/// assert_eq!(normalize_label("olga.s"), None);
/// assert_eq!(normalize_label("ab"), None);
/// assert_eq!(normalize_label("-olga"), None);
/// assert_eq!(normalize_label("ольга"), None);
/// ```
pub fn normalize_label(text: &str) -> Option<String> {
    let label = text.trim().to_ascii_lowercase();
    let bytes = label.as_bytes();
    let valid = (MIN_LABEL_LEN..=MAX_LABEL_LEN).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(b))
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric();
    valid.then_some(label)
}

/// A name or handle as a person typed it into a field of its own, in its stored form:
/// like [`normalize_label`], but one leading `@` is allowed (the short form shows a
/// handle as `@smiths`, so a copied one keeps it). Only for input; the hub's API and
/// everything stored take [`normalize_label`]'s strict form.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::read_label;
///
/// assert_eq!(read_label(" @MyLib ").as_deref(), Some("mylib"));
/// assert_eq!(read_label("mylib").as_deref(), Some("mylib"));
/// assert_eq!(read_label("@@mylib"), None);
/// assert_eq!(read_label("mylib@"), None);
/// assert_eq!(read_label("@"), None);
/// ```
pub fn read_label(text: &str) -> Option<String> {
    normalize_label(strip_handle_mark(text.trim()))
}

/// The lookalike skeleton of a normalized handle (V3 S12, Phase 44 decision 4): `_`
/// and `-` dropped, then `rn` read as `m`, `0` as `o`, and `i` and `1` as `l`. Two
/// handles with the same skeleton look alike, and a hub refuses a new handle whose
/// skeleton is taken. Strict for now: only these folds.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::handle_skeleton;
///
/// assert_eq!(handle_skeleton("smiths"), handle_skeleton("sm1ths"));
/// assert_eq!(handle_skeleton("modern"), handle_skeleton("rnodern"));
/// assert_eq!(handle_skeleton("the-smiths"), handle_skeleton("thesmiths"));
/// assert_ne!(handle_skeleton("smiths"), handle_skeleton("smith"));
/// ```
pub fn handle_skeleton(handle: &str) -> String {
    let bare: String = (handle.chars())
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    bare.replace("rn", "m")
        .chars()
        .map(|c| match c {
            '0' => 'o',
            'i' | '1' => 'l',
            c => c,
        })
        .collect()
}

/// A hub's name in its stored form (trimmed, lower case), or `None` if it is not one:
/// DNS labels of ASCII letters, digits and `-` (1–63 characters each, not starting or
/// ending with `-`) joined by dots, optionally followed by `:port`. No trailing dot,
/// no Unicode (an internationalized name is given in its `xn--` form), no IPv6
/// literal.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::normalize_hub;
///
/// assert_eq!(normalize_hub(" Hub.Shelfgauge.org ").as_deref(), Some("hub.shelfgauge.org"));
/// assert_eq!(normalize_hub("127.0.0.1:8743").as_deref(), Some("127.0.0.1:8743"));
/// assert_eq!(normalize_hub("hub.example.org."), None);
/// assert_eq!(normalize_hub("хаб.рф"), None);
/// ```
pub fn normalize_hub(text: &str) -> Option<String> {
    let hub = text.trim().to_ascii_lowercase();
    if hub.is_empty() || hub.len() > MAX_HUB_LEN {
        return None;
    }
    let (host, port) = match hub.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (hub.as_str(), None),
    };
    if let Some(port) = port {
        let valid = !port.is_empty()
            && port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p));
        if !valid {
            return None;
        }
    }
    let valid = host.split('.').all(|label| {
        let bytes = label.as_bytes();
        (1..=63).contains(&bytes.len())
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && bytes[0] != b'-'
            && bytes[bytes.len() - 1] != b'-'
    });
    valid.then_some(hub)
}

/// A person's address in the form signed in with on their own hub, `name.handle` (a
/// leading `@` allowed), split into its normalized parts, or `None` if it is not one.
/// The hub's own sign-in takes only this form (the hub is the page's own; the reader
/// cuts a full address of its own hub down to it).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::parse_sign_in;
///
/// let (name, handle) = parse_sign_in(" Olga.Smiths ").unwrap();
/// assert_eq!((name.as_str(), handle.as_str()), ("olga", "smiths"));
/// assert!(parse_sign_in("@olga.smiths").is_some());
/// assert_eq!(parse_sign_in("olga"), None);
/// assert_eq!(parse_sign_in("olga@smiths"), None);
/// ```
pub fn parse_sign_in(text: &str) -> Option<(String, String)> {
    let text = strip_handle_mark(text.trim());
    if text.contains('@') {
        return None;
    }
    let (name, handle) = text.split_once('.')?;
    Some((normalize_label(name)?, normalize_label(handle)?))
}

/// `text` without one leading `@` (the mark of a short address, as a handle).
fn strip_handle_mark(text: &str) -> &str {
    text.strip_prefix('@').unwrap_or(text)
}

/// The key of an account in the hub's own bookkeeping (rate limits, fake salts):
/// `name.handle`, unambiguous since neither part has a dot.
pub fn account_key(name: &str, handle: &str) -> String {
    format!("{name}.{handle}")
}

/// An address: a library, a person in a library, or a pattern of all people of a
/// library. Every part is normalized; the hub is always known (a partial form is
/// completed from [`Here`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Address {
    /// A library, `smiths@hub`; also its mailbox.
    Library {
        /// The library's handle.
        handle: String,
        /// The hub's name.
        hub: String,
    },
    /// A person, `olga.smiths@hub`.
    Person {
        /// The person's name in the library.
        name: String,
        /// The library's handle.
        handle: String,
        /// The hub's name.
        hub: String,
    },
    /// Everyone of a library, `*.smiths@hub`.
    Pattern {
        /// The library's handle.
        handle: String,
        /// The hub's name.
        hub: String,
    },
}

/// Where an address is read or shown from: the viewer's hub and, for a person, their
/// own library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Here<'a> {
    /// The viewer's hub (normalized, as [`normalize_hub`] gives it).
    pub hub: &'a str,
    /// The viewer's library handle, if the viewer is a person of a library.
    pub library: Option<&'a str>,
}

/// How a single label without `@` (`smiths`, `olga`) is read: as a library on one's
/// own hub, or as a person in one's own library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bare {
    /// `smiths` is the library `smiths` on the viewer's hub.
    Library,
    /// `olga` is the person `olga` in the viewer's library.
    Person,
}

/// Why a text is not an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressError {
    /// Nothing was given.
    Empty,
    /// The shape is wrong (two `@`, two dots, a `*` out of place).
    Form,
    /// The name breaks the format.
    Name,
    /// The library's handle breaks the format.
    Handle,
    /// The hub's name is not a DNS name.
    Hub,
    /// A bare name was given, but the viewer has no library to complete it with.
    NoLibrary,
}

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "Enter an address.",
            Self::Form => "This is not an address (name.library or library@hub).",
            Self::Name => {
                "A name has 3–32 characters: a–z, 0–9, _ and -, starting and ending with a letter or digit."
            }
            Self::Handle => {
                "A library's name has 3–32 characters: a–z, 0–9, _ and -, starting and ending with a letter or digit."
            }
            Self::Hub => "The part after @ is not a hub's name.",
            Self::NoLibrary => "Give the library too: name.library.",
        })
    }
}

impl std::error::Error for AddressError {}

/// Reads an address in its full or partial form from where `here` is; a single label
/// without `@` is read as `bare` says (with `@hub` it is always a library).
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::{parse, Address, Bare, Here};
///
/// let here = Here { hub: "hub.shelfgauge.org", library: Some("smiths") };
/// assert_eq!(
///     parse("olga", here, Bare::Person).unwrap(),
///     Address::Person { name: "olga".into(), handle: "smiths".into(), hub: "hub.shelfgauge.org".into() },
/// );
/// assert_eq!(
///     parse("@brothers", here, Bare::Library).unwrap().to_string(),
///     "brothers@hub.shelfgauge.org",
/// );
/// assert_eq!(
///     parse("*.smiths@other.example", here, Bare::Library).unwrap().to_string(),
///     "*.smiths@other.example",
/// );
/// ```
pub fn parse(text: &str, here: Here<'_>, bare: Bare) -> Result<Address, AddressError> {
    let text = strip_handle_mark(text.trim());
    if text.is_empty() {
        return Err(AddressError::Empty);
    }
    let (left, hub) = match text.split_once('@') {
        Some((_, rest)) if rest.contains('@') => return Err(AddressError::Form),
        Some((left, hub)) => (left, Some(normalize_hub(hub).ok_or(AddressError::Hub)?)),
        None => (text, None),
    };
    let given_hub = hub.is_some();
    let hub = hub.unwrap_or_else(|| here.hub.to_owned());
    let handle = |text: &str| normalize_label(text).ok_or(AddressError::Handle);
    if let Some(rest) = left.strip_prefix("*.") {
        if rest.contains('.') || rest.contains('*') {
            return Err(AddressError::Form);
        }
        return Ok(Address::Pattern {
            handle: handle(rest)?,
            hub,
        });
    }
    if left.contains('*') {
        return Err(AddressError::Form);
    }
    match left.split_once('.') {
        Some((_, rest)) if rest.contains('.') => Err(AddressError::Form),
        Some((name, library)) => Ok(Address::Person {
            name: normalize_label(name).ok_or(AddressError::Name)?,
            handle: handle(library)?,
            hub,
        }),
        None if given_hub || bare == Bare::Library => Ok(Address::Library {
            handle: handle(left)?,
            hub,
        }),
        None => Ok(Address::Person {
            name: normalize_label(left).ok_or(AddressError::Name)?,
            handle: here.library.ok_or(AddressError::NoLibrary)?.to_owned(),
            hub,
        }),
    }
}

impl Address {
    /// The hub the address belongs to.
    pub fn hub(&self) -> &str {
        match self {
            Self::Library { hub, .. } | Self::Person { hub, .. } | Self::Pattern { hub, .. } => hub,
        }
    }

    /// The library's handle.
    pub fn handle(&self) -> &str {
        match self {
            Self::Library { handle, .. }
            | Self::Person { handle, .. }
            | Self::Pattern { handle, .. } => handle,
        }
    }

    /// The short form on the viewer's own hub, a handle with a leading `@`
    /// (`@olga.smiths`, `@smiths`; a pattern `*.smiths`), and the full form for an
    /// address of another hub. For one's own address and anything passed on, use the
    /// full form ([`Address`]'s `Display`).
    ///
    /// # Examples
    ///
    /// ```
    /// use shelfgauge_core::address::{parse, Bare, Here};
    ///
    /// let mine = Here { hub: "hub.shelfgauge.org", library: Some("smiths") };
    /// let olga = parse("olga.smiths@hub.shelfgauge.org", mine, Bare::Person).unwrap();
    /// assert_eq!(olga.display_from(mine), "@olga.smiths");
    /// let other_hub = Here { hub: "other.example", library: None };
    /// assert_eq!(olga.display_from(other_hub), "olga.smiths@hub.shelfgauge.org");
    /// ```
    pub fn display_from(&self, here: Here<'_>) -> String {
        if self.hub() != here.hub {
            return self.to_string();
        }
        match self {
            Self::Library { handle, .. } => format!("@{handle}"),
            Self::Person { name, handle, .. } => format!("@{name}.{handle}"),
            Self::Pattern { handle, .. } => format!("*.{handle}"),
        }
    }
}

impl fmt::Display for Address {
    /// The full form, `olga.smiths@hub.shelfgauge.org`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Library { handle, hub } => write!(f, "{handle}@{hub}"),
            Self::Person { name, handle, hub } => write!(f, "{name}.{handle}@{hub}"),
            Self::Pattern { handle, hub } => write!(f, "*.{handle}@{hub}"),
        }
    }
}

/// An address with its display name, as in mail: `Ольга Смирнова <olga.smiths@hub>`.
/// The display name is trimmed and loses `<`, `>` and line breaks (they would read as
/// a second address); an empty one leaves the address alone.
///
/// # Examples
///
/// ```
/// use shelfgauge_core::address::with_display_name;
///
/// assert_eq!(
///     with_display_name(" Ольга Смирнова ", "olga.smiths@hub.shelfgauge.org"),
///     "Ольга Смирнова <olga.smiths@hub.shelfgauge.org>",
/// );
/// assert_eq!(with_display_name("", "olga.smiths"), "olga.smiths");
/// ```
pub fn with_display_name(display_name: &str, address: &str) -> String {
    let name: String = display_name
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r'))
        .collect();
    let name = name.trim();
    if name.is_empty() {
        address.to_owned()
    } else {
        format!("{name} <{address}>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB: &str = "hub.shelfgauge.org";

    #[test]
    fn skeletons_fold_the_lookalikes_only() {
        let alike = [
            ("smiths", "sm1ths"),
            ("smiths", "smlths"),
            ("olga", "0lga"),
            ("modern", "rnodern"),
            ("the-smiths", "the_smiths"),
            ("the-smiths", "thesmiths"),
            ("burns", "bums"),
            ("r-n-r", "mr"),
            ("library", "llbrary"),
        ];
        for (a, b) in alike {
            assert_eq!(handle_skeleton(a), handle_skeleton(b), "{a} {b}");
        }
        let different = [
            ("smiths", "smith"),
            ("smiths", "5miths"),
            ("waves", "vvaves"),
            ("olga", "olgo"),
            ("anna", "arma"),
        ];
        for (a, b) in different {
            assert_ne!(handle_skeleton(a), handle_skeleton(b), "{a} {b}");
        }
        assert_eq!(handle_skeleton("rn0-1i"), "moll");
    }

    fn mine() -> Here<'static> {
        Here {
            hub: HUB,
            library: Some("smiths"),
        }
    }

    fn library(handle: &str, hub: &str) -> Address {
        Address::Library {
            handle: handle.into(),
            hub: hub.into(),
        }
    }

    fn person(name: &str, handle: &str, hub: &str) -> Address {
        Address::Person {
            name: name.into(),
            handle: handle.into(),
            hub: hub.into(),
        }
    }

    fn pattern(handle: &str, hub: &str) -> Address {
        Address::Pattern {
            handle: handle.into(),
            hub: hub.into(),
        }
    }

    #[test]
    fn labels_follow_the_format() {
        for ok in ["abc", "a_b-c", "0lga", &"x".repeat(32), "ABC"] {
            assert!(normalize_label(ok).is_some(), "{ok}");
        }
        for bad in [
            "",
            "ab",
            &"x".repeat(33),
            "a b",
            "a.b",
            "_ab",
            "ab_",
            "a@b",
            "ёлка",
            "a/b",
            "a*b",
        ] {
            assert_eq!(normalize_label(bad), None, "{bad}");
        }
        assert_eq!(normalize_label("  MiXeD  ").as_deref(), Some("mixed"));
    }

    #[test]
    fn hubs_are_dns_names_with_an_optional_port() {
        for (text, stored) in [
            ("hub.shelfgauge.org", "hub.shelfgauge.org"),
            ("HUB.Example.ORG", "hub.example.org"),
            ("localhost", "localhost"),
            ("a.localhost:8443", "a.localhost:8443"),
            ("127.0.0.1:8743", "127.0.0.1:8743"),
            ("xn--80ak6aa92e.com", "xn--80ak6aa92e.com"),
        ] {
            assert_eq!(normalize_hub(text).as_deref(), Some(stored), "{text}");
        }
        for bad in [
            "",
            "hub.example.org.",
            ".hub.example.org",
            "hub..example.org",
            "-hub.example.org",
            "hub-.example.org",
            "hub_x.example.org",
            "хаб.рф",
            "[::1]:8743",
            "hub.example.org:",
            "hub.example.org:0",
            "hub.example.org:65536",
            "hub.example.org:80a",
            "hub example.org",
            &format!("{}.org", "a".repeat(64)),
        ] {
            assert_eq!(normalize_hub(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_row_of_the_concepts_table_parses() {
        let here = mine();
        for (text, bare, address) in [
            (
                "smiths@hub.shelfgauge.org",
                Bare::Person,
                library("smiths", HUB),
            ),
            ("smiths", Bare::Library, library("smiths", HUB)),
            (
                "olga.smiths@hub.shelfgauge.org",
                Bare::Library,
                person("olga", "smiths", HUB),
            ),
            ("olga.smiths", Bare::Library, person("olga", "smiths", HUB)),
            ("olga", Bare::Person, person("olga", "smiths", HUB)),
            ("@olga.smiths", Bare::Library, person("olga", "smiths", HUB)),
            ("@smiths", Bare::Library, library("smiths", HUB)),
            (
                "@olga.smiths@hub.shelfgauge.org",
                Bare::Library,
                person("olga", "smiths", HUB),
            ),
            (
                "*.smiths@hub.shelfgauge.org",
                Bare::Person,
                pattern("smiths", HUB),
            ),
            ("*.smiths", Bare::Person, pattern("smiths", HUB)),
            (
                " Olga.Smiths@Other.Example ",
                Bare::Person,
                person("olga", "smiths", "other.example"),
            ),
        ] {
            assert_eq!(parse(text, here, bare), Ok(address), "{text}");
        }
    }

    #[test]
    fn a_bare_label_with_a_hub_is_a_library() {
        assert_eq!(
            parse("brothers@other.example", mine(), Bare::Person),
            Ok(library("brothers", "other.example"))
        );
    }

    #[test]
    fn broken_addresses_say_why() {
        let here = mine();
        for (text, error) in [
            ("", AddressError::Empty),
            ("   ", AddressError::Empty),
            ("@", AddressError::Empty),
            ("@@olga.smiths", AddressError::Handle),
            ("a@b@c", AddressError::Form),
            ("olga.smiths.x", AddressError::Form),
            ("olga.smiths.x@hub.shelfgauge.org", AddressError::Form),
            ("*.smiths.x", AddressError::Form),
            ("**.smiths", AddressError::Form),
            ("ol*ga.smiths", AddressError::Form),
            ("ol.smiths", AddressError::Name),
            ("olga.sm", AddressError::Handle),
            ("*.sm", AddressError::Handle),
            ("olga.smiths@", AddressError::Hub),
            ("olga.smiths@hub.shelfgauge.org.", AddressError::Hub),
            ("olga.smiths@хаб.рф", AddressError::Hub),
            ("ольга.smiths", AddressError::Name),
            (".smiths", AddressError::Name),
        ] {
            assert_eq!(parse(text, here, Bare::Person), Err(error), "{text}");
        }
        let nowhere = Here {
            hub: HUB,
            library: None,
        };
        assert_eq!(
            parse("olga", nowhere, Bare::Person),
            Err(AddressError::NoLibrary)
        );
        assert_eq!(
            parse("olga", nowhere, Bare::Library),
            Ok(library("olga", HUB))
        );
    }

    #[test]
    fn the_shortest_unambiguous_form_is_shown() {
        let mine = mine();
        let neighbour = Here {
            hub: HUB,
            library: Some("brothers"),
        };
        let operator = Here {
            hub: HUB,
            library: None,
        };
        let abroad = Here {
            hub: "other.example",
            library: Some("smiths"),
        };
        let cases = [
            (
                person("olga", "smiths", HUB),
                ["@olga.smiths", "@olga.smiths", "@olga.smiths"],
            ),
            (library("smiths", HUB), ["@smiths", "@smiths", "@smiths"]),
            (pattern("smiths", HUB), ["*.smiths", "*.smiths", "*.smiths"]),
        ];
        for (address, [in_library, on_hub, as_operator]) in cases {
            assert_eq!(address.display_from(mine), in_library);
            assert_eq!(address.display_from(neighbour), on_hub);
            assert_eq!(address.display_from(operator), as_operator);
            assert_eq!(address.display_from(abroad), address.to_string());
            // What is shown reads back as the same address.
            let bare = match address {
                Address::Library { .. } => Bare::Library,
                _ => Bare::Person,
            };
            for here in [mine, neighbour, operator, abroad] {
                assert_eq!(
                    parse(&address.display_from(here), here, bare).as_ref(),
                    Ok(&address)
                );
            }
        }
    }

    #[test]
    fn the_sign_in_form_is_name_dot_library() {
        assert_eq!(
            parse_sign_in("Olga.Smiths"),
            Some(("olga".to_owned(), "smiths".to_owned()))
        );
        assert_eq!(
            parse_sign_in(" @olga.smiths"),
            Some(("olga".to_owned(), "smiths".to_owned()))
        );
        for bad in [
            "olga",
            "olga@smiths",
            "olga.smiths@hub.shelfgauge.org",
            "olga.smiths.x",
            ".smiths",
            "olga.",
            "ol.smiths",
            "*.smiths",
            "olga smiths",
        ] {
            assert_eq!(parse_sign_in(bad), None, "{bad}");
        }
        assert_eq!(account_key("olga", "smiths"), "olga.smiths");
    }

    #[test]
    fn display_names_cannot_forge_a_second_address() {
        assert_eq!(
            with_display_name("Eve <eve.x@evil.example>", "olga.smiths"),
            "Eve eve.x@evil.example <olga.smiths>"
        );
        assert_eq!(with_display_name(" \n ", "olga.smiths"), "olga.smiths");
    }

    #[test]
    fn a_typed_label_may_keep_one_leading_mark() {
        for typed in ["mylib", "@mylib", " @MyLib ", "\t@mylib", "@ mylib"] {
            assert_eq!(read_label(typed).as_deref(), Some("mylib"), "{typed:?}");
        }
        for typed in ["@@mylib", "mylib@", "my@lib", "@", "", "@ab", "@-mylib"] {
            assert_eq!(read_label(typed), None, "{typed:?}");
        }
        // The stored form stays strict.
        assert_eq!(normalize_label("@mylib"), None);
    }
}
