//! The reading view shared by the library's read page (`templates/read.html`) and the
//! hub's reader app (`templates/hub/read.html`): what the partials `reader_*.html` read.
//!
//! The library fills it for one part of a book ([`ReaderView`] built by
//! `routes::read`); the hub's page is static and empty ([`ReaderView::shell`]), and
//! its app (`assets/hub/hub.js`) fills in the same regions on the device. The parity
//! test `tests/reader_markup.rs` keeps the two pages equal but for a listed set of
//! intended differences.

use crate::annotations::results::FindResults;
use crate::config::AnnotationsConfig;
use crate::render::outline::{ChapterTick, PartProgress, SHARE_SCALE};

/// One part of a book in the reading view, or the hub's empty view.
pub(crate) struct ReaderView {
    pub(crate) book_title: String,
    /// The authors, comma-separated (the card and the focus mode's running head).
    pub(crate) book_authors: String,
    /// The book's card (the library), the Bookshelf (the hub, until the app links the
    /// book's card in Explore).
    pub(crate) card_href: String,
    pub(crate) part_title: String,
    /// The running head before the reader updates it: the title in effect where the
    /// part starts, else (`None`) the authors and the book title.
    pub(crate) head_title: Option<String>,
    /// The part's text (escaped HTML from the renderer).
    pub(crate) html: String,
    /// The contents (escaped HTML from the renderer); empty: none.
    pub(crate) toc: String,
    /// The hub: the Contents tab is there (hidden) and its panel empty, for the app to
    /// fill in or remove; the library renders neither for a book without contents.
    pub(crate) toc_always: bool,
    /// The links to the neighbouring parts; `None`: empty bars the app fills in.
    pub(crate) parts: Option<PartsNav>,
    /// The chapters on the status line's track.
    pub(crate) chapters: Vec<ChapterTick>,
    /// The book's read URL; the track adds `?progress=` to it. Empty: none yet.
    pub(crate) read_href: String,
    /// The reading progress over this part (the focus mode's status line).
    pub(crate) progress: Option<PartProgress>,
    /// The status line's figure before the reader updates it.
    pub(crate) progress_label: String,
    /// URL to create annotations (POST) and to fetch the lists (GET); `device` on the
    /// hub (`window.shelfgaugeSource`).
    pub(crate) annotations_href: String,
    /// URL to save the reading position; empty when positions are not remembered,
    /// `device` on the hub.
    pub(crate) position_href: String,
    /// The saved reading position as `b<n>:<offset>` (empty without one): what
    /// `reader.js` does not save again. `None`: not known to the page (the hub's app
    /// sets it).
    pub(crate) saved_position: Option<String>,
    pub(crate) max_text: u32,
    pub(crate) max_note: u32,
    /// The hub: the status line's marks (places not sent yet, unread letters).
    pub(crate) hub_marks: bool,
}

impl ReaderView {
    /// The hub's empty view under the base path `base`, filled in by its app.
    pub(crate) fn shell(base: &str) -> Self {
        let limits = AnnotationsConfig::default();
        Self {
            book_title: "Bookshelf".to_owned(),
            book_authors: String::new(),
            card_href: format!("{base}/"),
            part_title: String::new(),
            head_title: Some(String::new()),
            html: "<p class=\"hub-status\" role=\"status\">Opening the book…</p>".to_owned(),
            toc: String::new(),
            toc_always: true,
            parts: None,
            chapters: Vec::new(),
            read_href: String::new(),
            progress: None,
            progress_label: String::new(),
            annotations_href: "device".to_owned(),
            position_href: "device".to_owned(),
            saved_position: None,
            max_text: limits.max_text_length,
            max_note: limits.max_note_length,
            hub_marks: true,
        }
    }

    /// The status line's figure for `progress`: the share at the start of the part, or
    /// 100 % for a part of notes (they come after the main text).
    pub(crate) fn progress_label(progress: Option<&PartProgress>) -> String {
        progress.map_or_else(
            || "100 %".to_owned(),
            |p| format!("{} %", p.start * 100 / SHARE_SCALE),
        )
    }
}

/// The bars above and below the text: the neighbouring parts and where this one is.
pub(crate) struct PartsNav {
    pub(crate) prev: Option<PartLink>,
    pub(crate) next: Option<PartLink>,
    /// `Part n of m`.
    pub(crate) label: String,
}

/// A neighbouring part.
pub(crate) struct PartLink {
    pub(crate) href: String,
    pub(crate) title: String,
}

/// The top bar's search in the book and the Search tab: its form and, with a `find`
/// parameter, the results.
pub(crate) struct FindPanel {
    /// The form's target: the read page (the part goes in a hidden field). Empty: no
    /// target (the hub's app searches on the device).
    pub(crate) action: String,
    /// The live search's URL, without the query.
    pub(crate) href: String,
    /// The current 1-based part.
    pub(crate) part: usize,
    pub(crate) query: String,
    pub(crate) results: Option<FindResults>,
}

impl FindPanel {
    /// The hub's: no target, no query, no results (its app fills them in).
    pub(crate) fn shell() -> Self {
        Self {
            action: String::new(),
            href: String::new(),
            part: 1,
            query: String::new(),
            results: None,
        }
    }
}
