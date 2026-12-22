//! XHTML documents → the book model: the converter shared by EPUB and HTML.
//!
//! 1. A document's body is converted to a flat list of *items* (see
//!    [`format::sections`](crate::format::sections)): top-level blocks and headings
//!    (`h1`–`h6`). Wrapper elements (`div`, `section`, `body`, ...) are not blocks;
//!    their content joins the flow, and a run of inline content outside a paragraph
//!    becomes one paragraph.
//! 2. Footnotes (`aside` and other elements typed `footnote`, `endnote`, `rearnote`, or
//!    with the role `doc-footnote` / `doc-endnote`), note collections (`endnotes`,
//!    `footnotes`, `rearnotes`, `doc-endnotes`) and non-linear documents are moved to a
//!    notes body, one section per note (a non-linear document of several notes, each
//!    under a heading of its own, one section per heading).
//! 3. Element ids become anchors: each id is the key `path#id` (a document itself is
//!    `path`), attached to the first block completed at or after the element, and
//!    links to keys are rewritten to the anchor of that block. A link whose target is
//!    not part of the text is kept as plain text.
//!
//! Images are loaded through [`Resources`] when first referenced; anything that is not
//! a known raster type (SVG included) is left out. Cutting the items into sections is
//! up to the format (EPUB: its table of contents).

use std::collections::{BTreeMap, HashMap, HashSet};

use roxmltree::Node;

use crate::format::ParseError;
use crate::format::model::{
    Align, Block, BlockKind, Body, BookContent, Image, ImageRef, Inline, LinkTarget, Section,
    Table, TableCell, TableRow,
};
use crate::format::sections::{Item, as_subtitle};
use crate::format::xml::{
    extend_merged, normalize_space, push_text, sniff_image_mime, trim_end, trim_start,
};

pub(crate) mod document;
mod entities;
pub(crate) mod paths;

use document::OPS_NS;
use paths::{has_scheme, resolve};

/// Maximum element nesting converted structurally; deeper content is kept as plain text.
pub(crate) const MAX_DEPTH: usize = 64;

/// The files of a book next to its documents (images; EPUB: also the documents).
pub(crate) trait Resources {
    /// Reads the file at `path`; `Ok(None)` if there is none.
    fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>, ParseError>;

    /// Whether the file at `path` may be used (not encrypted).
    fn usable(&self, path: &str) -> bool {
        let _ = path;
        true
    }
}

/// A book without files of its own (an HTML page, a description).
pub(crate) struct NoResources;

impl Resources for NoResources {
    fn read(&mut self, _: &str) -> Result<Option<Vec<u8>>, ParseError> {
        Ok(None)
    }
}

/// The blocks of an HTML fragment (a book description): no images, links only to
/// URLs.
pub(crate) fn fragment_blocks(root: Node<'_, '_>) -> Vec<Block> {
    let mut none = NoResources;
    let mut converter = Converter::new(&mut none);
    let mut items = Vec::new();
    converter.flow(root, 0, false, &mut items);
    let mut wrapper = vec![Body::main(Section {
        blocks: items.into_iter().map(Item::into_block).collect(),
        ..Section::default()
    })];
    converter.resolve_links(&mut wrapper);
    std::mem::take(&mut wrapper[0].section.blocks)
}

/// The anchor key of a document (`path`) or an element in it (`path#id`).
pub(crate) fn key(path: &str, fragment: Option<&str>) -> String {
    match fragment {
        Some(fragment) => format!("{path}#{fragment}"),
        None => path.to_owned(),
    }
}

fn is(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name)
}

/// The `epub:type` tokens and the `role` of an element.
fn types<'a>(node: Node<'a, '_>) -> impl Iterator<Item = &'a str> {
    node.attribute((OPS_NS, "type"))
        .unwrap_or_default()
        .split_whitespace()
        .chain(
            node.attribute("role")
                .unwrap_or_default()
                .split_whitespace(),
        )
}

fn has_type(node: Node<'_, '_>, wanted: &[&str]) -> bool {
    types(node).any(|t| wanted.contains(&t))
}

/// A single note: `aside` typed as a note, or any element typed as a footnote or
/// endnote.
fn is_note(node: Node<'_, '_>) -> bool {
    has_type(
        node,
        &[
            "footnote",
            "endnote",
            "rearnote",
            "doc-footnote",
            "doc-endnote",
        ],
    ) || (is(node, "aside") && has_type(node, &["note"]))
}

/// A collection of notes.
fn is_notes_container(node: Node<'_, '_>) -> bool {
    has_type(
        node,
        &["footnotes", "endnotes", "rearnotes", "doc-endnotes"],
    )
}

/// How an element is converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Left out with its content.
    Skip,
    /// Inline content.
    Inline,
    /// A block (or a wrapper of blocks).
    Block,
}

fn role(node: Node<'_, '_>) -> Role {
    if node.is_text() {
        return Role::Inline;
    }
    if !node.is_element() || node.has_attribute("hidden") {
        return Role::Skip;
    }
    let name = node.tag_name().name().to_ascii_lowercase();
    match name.as_str() {
        "script" | "style" | "head" | "title" | "meta" | "link" | "template" | "audio"
        | "video" | "iframe" | "object" | "embed" | "canvas" | "map" | "input" | "button"
        | "select" | "textarea" | "noscript" | "rp" => Role::Skip,
        "nav"
            if has_type(
                node,
                &["toc", "landmarks", "page-list", "doc-toc", "doc-pagelist"],
            ) =>
        {
            Role::Skip
        }
        "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "body" | "aside"
        | "nav" | "hgroup" | "figure" | "figcaption" | "blockquote" | "ul" | "ol" | "li" | "dl"
        | "dt" | "dd" | "pre" | "hr" | "table" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        | "center" | "address" | "details" | "summary" | "fieldset" | "legend" | "form" | "svg"
        | "html" => Role::Block,
        "img" if !is_inline_image(node) => Role::Block,
        _ if is_note(node) || is_notes_container(node) => Role::Block,
        // An inline element around blocks (invalid, but seen) is a wrapper.
        _ if node.children().any(|c| role(c) == Role::Block) => Role::Block,
        _ => Role::Inline,
    }
}

/// An image inside a line of text (with text around it in the same parent).
fn is_inline_image(node: Node<'_, '_>) -> bool {
    node.parent().is_some_and(|parent| {
        parent
            .children()
            .any(|c| c.is_text() && !normalize_space(c.text().unwrap_or_default()).is_empty())
    })
}

/// Converts the documents of one book (see the [module docs](self)).
pub(crate) struct Converter<'r, R: Resources> {
    resources: &'r mut R,
    /// The entry path of the current document.
    doc: String,
    /// Anchor keys waiting for the next completed block.
    pending: Vec<String>,
    /// Every key → the anchor of the block it belongs to.
    aliases: HashMap<String, String>,
    images: BTreeMap<String, Image>,
    /// Image paths that could not be used.
    bad_images: HashSet<String>,
    notes: Vec<Section>,
    notes_title: Option<Block>,
}

impl<'r, R: Resources> Converter<'r, R> {
    /// A converter reading images (and documents) from `resources`.
    pub(crate) fn new(resources: &'r mut R) -> Self {
        Self {
            resources,
            doc: String::new(),
            pending: Vec::new(),
            aliases: HashMap::new(),
            images: BTreeMap::new(),
            bad_images: HashSet::new(),
            notes: Vec::new(),
            notes_title: None,
        }
    }

    /// Reads a file of the book.
    pub(crate) fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>, ParseError> {
        self.resources.read(path)
    }

    /// Starts converting the document at `path`: its key `path` goes to the next block.
    pub(crate) fn start_document(&mut self, path: &str) {
        self.doc = path.to_owned();
        self.pending.push(path.to_owned());
    }

    /// The anchor of the block a key (`path` or `path#id`) belongs to.
    pub(crate) fn anchor_of(&self, key: &str) -> Option<&str> {
        self.aliases.get(key).map(String::as_str)
    }

    /// Assembles the book from the main body's root section: the notes body, links
    /// resolved, and only the images still referenced.
    pub(crate) fn finish_book(mut self, main: Section) -> BookContent {
        let mut bodies = vec![Body::main(main)];
        if !self.notes.is_empty() {
            bodies.push(Body::notes(Section {
                title: self.notes_title.take().into_iter().collect(),
                children: std::mem::take(&mut self.notes),
                ..Section::default()
            }));
        }
        self.resolve_links(&mut bodies);
        // Images of left-out documents (a cover page) are not kept.
        let mut used = HashSet::new();
        for body in &mut bodies {
            for_each_block_mut(&mut body.section, &mut |block| {
                if let BlockKind::Image(image) = &block.kind {
                    used.insert(image.id.clone());
                }
                for inlines in inline_lists_mut(&mut block.kind) {
                    collect_images(inlines, &mut used);
                }
            });
        }
        let mut images = std::mem::take(&mut self.images);
        images.retain(|id, _| used.contains(id));
        BookContent::new(bodies, images)
    }

    /// Records the id of `node` as pending.
    fn record_id(&mut self, node: Node<'_, '_>) {
        if let Some(id) = node
            .attribute("id")
            .map(str::trim)
            .filter(|id| !id.is_empty())
            && !self.doc.is_empty()
        {
            self.pending.push(key(&self.doc, Some(id)));
        }
    }

    /// A completed block: it takes the pending keys.
    fn finish(&mut self, kind: BlockKind) -> Block {
        let mut block = Block::new(kind);
        if let Some(first) = self.pending.first().cloned() {
            for key in self.pending.drain(..) {
                self.aliases.entry(key).or_insert_with(|| first.clone());
            }
            block.anchor = Some(first);
        }
        block
    }

    /// Converts a linear document's body into items (notes are set aside).
    pub(crate) fn document(&mut self, body: Node<'_, '_>, out: &mut Vec<Item>) {
        if is_notes_container(body) {
            self.notes_container(body, 0);
        } else {
            self.flow(body, 0, true, out);
        }
    }

    /// Converts a non-linear document into one notes section; a document with nothing
    /// but images (a cover page) is left out.
    pub(crate) fn nonlinear(&mut self, body: Node<'_, '_>) {
        let saved = std::mem::take(&mut self.pending);
        self.pending.push(self.doc.clone());
        let mut items = Vec::new();
        self.document(body, &mut items);
        self.pending = saved;
        let has_text = items
            .iter()
            .any(|item| !item.block().plain_text().trim().is_empty());
        if !has_text {
            return;
        }
        if let Some(sections) = self.split_at_headings(&mut items) {
            self.notes.extend(sections);
            return;
        }
        let mut section = Section::default();
        let mut items = items.into_iter().peekable();
        if let Some(Item::Heading(..)) = items.peek()
            && let Some(Item::Heading(_, heading)) = items.next()
        {
            section.title.push(heading);
        }
        section.blocks = items.map(Item::into_block).collect();
        self.notes.push(section);
    }

    /// A non-linear document of many notes, each under a heading of its own (as books
    /// converted from FB2 have it: `<h1>2</h1><div id="n_2">…</div>`), as one notes
    /// section per note heading, so that a note link shows its note alone. A first
    /// heading followed at once by another one is the document's title: it names the
    /// notes body (if nothing names it yet) and is left out when choosing the note
    /// headings, which are the highest ones after it. Content before the first note
    /// heading is a section without a title. `None`, and `items` left as they are, when
    /// fewer than two note headings have content under them: the document is one note.
    fn split_at_headings(&mut self, items: &mut Vec<Item>) -> Option<Vec<Section>> {
        let titled = matches!(items.as_slice(), [Item::Heading(..), Item::Heading(..), ..]);
        let first = usize::from(titled);
        let level = items[first..]
            .iter()
            .filter_map(|item| match item {
                Item::Heading(level, _) => Some(*level),
                Item::Block(_) => None,
            })
            .min()?;
        let starts_note = |i: usize| {
            matches!(items[i], Item::Heading(l, _) if l == level)
                && matches!(items.get(i + 1), Some(Item::Block(_)))
        };
        if (first..items.len()).filter(|&i| starts_note(i)).count() < 2 {
            return None;
        }
        let mut items = std::mem::take(items).into_iter();
        let mut out: Vec<Section> = Vec::new();
        if titled && let Some(Item::Heading(_, title)) = items.next() {
            if self.notes_title.is_none() {
                self.notes_title = Some(title);
            } else {
                out.push(Section {
                    title: vec![title],
                    ..Section::default()
                });
            }
        }
        let mut current: Option<Section> = None;
        for item in items {
            match item {
                Item::Heading(l, heading) if l <= level => {
                    out.extend(current.take());
                    current = Some(Section {
                        title: vec![heading],
                        ..Section::default()
                    });
                }
                other => current
                    .get_or_insert_with(Section::default)
                    .blocks
                    .push(other.into_block()),
            }
        }
        out.extend(current);
        Some(out)
    }

    /// Converts the children of `parent` at block level: runs of inline content become
    /// paragraphs. With `top`, headings are kept as heading items.
    fn flow(&mut self, parent: Node<'_, '_>, depth: usize, top: bool, out: &mut Vec<Item>) {
        let mut run: Vec<Node<'_, '_>> = Vec::new();
        for child in parent.children() {
            match role(child) {
                Role::Skip => {}
                Role::Inline => run.push(child),
                Role::Block => {
                    self.flush(&mut run, depth, out);
                    self.block(child, depth, top, out);
                }
            }
        }
        self.flush(&mut run, depth, out);
    }

    /// The blocks of the children of `parent` (headings as subtitles).
    fn blocks(&mut self, parent: Node<'_, '_>, depth: usize) -> Vec<Block> {
        let mut items = Vec::new();
        self.flow(parent, depth, false, &mut items);
        items.into_iter().map(Item::into_block).collect()
    }

    /// A run of inline nodes as one paragraph (nothing if it has no content).
    fn flush(&mut self, run: &mut Vec<Node<'_, '_>>, depth: usize, out: &mut Vec<Item>) {
        if run.is_empty() {
            return;
        }
        let mut inlines = Vec::new();
        for node in run.drain(..) {
            self.inline(node, depth, &mut inlines);
        }
        trim_start(&mut inlines);
        trim_end(&mut inlines);
        if !inlines.is_empty() {
            out.push(Item::Block(self.finish(BlockKind::Paragraph(inlines))));
        }
    }

    fn block(&mut self, node: Node<'_, '_>, depth: usize, top: bool, out: &mut Vec<Item>) {
        if is_note(node) {
            self.note(node, None, depth);
            return;
        }
        if is_notes_container(node) {
            self.notes_container(node, depth);
            return;
        }
        if depth > MAX_DEPTH {
            self.record_id(node);
            let text = normalize_space(&text_of(node));
            if !text.is_empty() {
                let kind = BlockKind::Paragraph(vec![Inline::Text(text)]);
                out.push(Item::Block(self.finish(kind)));
            }
            return;
        }
        self.record_id(node);
        let next = depth + 1;
        let name = node.tag_name().name().to_ascii_lowercase();
        let kind = match name.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let inlines = self.inlines(node, next);
                if inlines.is_empty() {
                    return;
                }
                let block = self.finish(BlockKind::Paragraph(inlines));
                out.push(if top {
                    Item::Heading(name.as_bytes()[1] - b'0', block)
                } else {
                    Item::Block(as_subtitle(block))
                });
                return;
            }
            "p" | "figcaption" | "summary" | "legend" | "dt" if !has_block_child(node) => {
                let inlines = self.inlines(node, next);
                if !inlines.is_empty() && only_images(&inlines) {
                    // A paragraph holding just an image is a picture, not a line.
                    for inline in inlines {
                        if let Inline::Image(image) = inline {
                            out.push(Item::Block(self.finish(BlockKind::Image(image))));
                        }
                    }
                    return;
                }
                if inlines.is_empty() || is_blank(&inlines) {
                    if node.children().next().is_none() && name != "p" {
                        return;
                    }
                    BlockKind::EmptyLine
                } else if name == "dt" {
                    BlockKind::Paragraph(vec![Inline::Strong(inlines)])
                } else {
                    BlockKind::Paragraph(inlines)
                }
            }
            "blockquote" => {
                let blocks = self.blocks(node, next);
                if blocks.is_empty() {
                    return;
                }
                BlockKind::Cite(blocks)
            }
            "ul" | "ol" => {
                let mut items = Vec::new();
                let mut stray = Vec::new();
                for child in node.children() {
                    if is(child, "li") {
                        self.flush_stray(&mut stray, next, &mut items);
                        self.record_id(child);
                        let blocks = self.blocks(child, next + 1);
                        items.push(self.finish(BlockKind::ListItem(blocks)));
                    } else if role(child) != Role::Skip {
                        stray.push(child);
                    }
                }
                self.flush_stray(&mut stray, next, &mut items);
                if items.is_empty() {
                    return;
                }
                let ordered = name == "ol";
                let start = node
                    .attribute("start")
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(1);
                BlockKind::List {
                    ordered,
                    start,
                    items,
                }
            }
            "pre" => {
                let mut inlines = Vec::new();
                for child in node.children() {
                    self.pre_inline(child, next, &mut inlines);
                }
                if inlines.is_empty() {
                    return;
                }
                BlockKind::Preformatted(inlines)
            }
            "hr" => {
                out.push(Item::Block(self.finish(BlockKind::Rule)));
                // A repaired document may have content inside `<hr>`.
                self.flow(node, next, top, out);
                return;
            }
            "table" => BlockKind::Table(self.table(node, next)),
            "img" => {
                if let Some(image) = self.image_ref(node, "src") {
                    out.push(Item::Block(self.finish(BlockKind::Image(image))));
                }
                self.flow(node, next, top, out);
                return;
            }
            "svg" => {
                // A cover page wraps its image in SVG; the SVG itself is never used.
                if let Some(image) = node
                    .descendants()
                    .filter(|n| is(*n, "image"))
                    .find_map(|n| self.image_ref(n, "href"))
                {
                    out.push(Item::Block(self.finish(BlockKind::Image(image))));
                }
                return;
            }
            _ => {
                // Wrappers (and inline elements around blocks).
                if has_type(node, &["pagebreak", "doc-pagebreak"]) {
                    return;
                }
                self.flow(node, next, top, out);
                return;
            }
        };
        out.push(Item::Block(self.finish(kind)));
    }

    /// Content of a list outside `li` elements, as an item of its own.
    fn flush_stray(&mut self, stray: &mut Vec<Node<'_, '_>>, depth: usize, items: &mut Vec<Block>) {
        if stray.is_empty() {
            return;
        }
        let mut out = Vec::new();
        let mut run = Vec::new();
        for node in stray.drain(..) {
            match role(node) {
                Role::Inline => run.push(node),
                Role::Block => {
                    self.flush(&mut run, depth, &mut out);
                    self.block(node, depth, false, &mut out);
                }
                Role::Skip => {}
            }
        }
        self.flush(&mut run, depth, &mut out);
        if !out.is_empty() {
            let blocks = out.into_iter().map(Item::into_block).collect();
            items.push(self.finish(BlockKind::ListItem(blocks)));
        }
    }

    /// One note as a notes section; `number` (an item of an ordered note list) becomes
    /// its title.
    fn note(&mut self, node: Node<'_, '_>, number: Option<u32>, depth: usize) {
        let saved = std::mem::take(&mut self.pending);
        self.record_id(node);
        let mut section = Section::default();
        if let Some(number) = number {
            let kind = BlockKind::Paragraph(vec![Inline::Text(number.to_string())]);
            section.title.push(self.finish(kind));
        }
        section.blocks = self.blocks(node, depth + 1);
        // Ids of an empty note go nowhere.
        self.pending = saved;
        if !section.blocks.is_empty() {
            self.notes.push(section);
        }
    }

    /// A collection of notes: list items and notes become notes sections, the first
    /// heading names the notes body, other content is a section of its own.
    fn notes_container(&mut self, node: Node<'_, '_>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let saved = std::mem::take(&mut self.pending);
        self.record_id(node);
        for child in node.children() {
            if role(child) == Role::Skip {
                continue;
            }
            let name = child.tag_name().name().to_ascii_lowercase();
            if matches!(name.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
                && self.notes_title.is_none()
            {
                self.record_id(child);
                let inlines = self.inlines(child, depth + 1);
                if !inlines.is_empty() {
                    self.notes_title = Some(self.finish(BlockKind::Paragraph(inlines)));
                }
            } else if name == "ol" || name == "ul" {
                let mut number = child
                    .attribute("start")
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(1);
                for item in child.children().filter(|c| is(*c, "li")) {
                    let shown = (name == "ol").then_some(number);
                    self.note(item, shown, depth + 1);
                    number = number.saturating_add(1);
                }
            } else if is_note(child) {
                self.note(child, None, depth + 1);
            } else if matches!(name.as_str(), "div" | "section" | "article" | "aside") {
                self.notes_container(child, depth + 1);
            } else {
                let mut items = Vec::new();
                match role(child) {
                    Role::Inline => self.flush(&mut vec![child], depth + 1, &mut items),
                    _ => self.block(child, depth + 1, false, &mut items),
                }
                if !items.is_empty() {
                    self.notes.push(Section {
                        blocks: items.into_iter().map(Item::into_block).collect(),
                        ..Section::default()
                    });
                }
            }
        }
        self.pending = saved;
    }

    fn table(&mut self, node: Node<'_, '_>, depth: usize) -> Table {
        let mut rows = Vec::new();
        let mut row_nodes = Vec::new();
        for child in node.children() {
            if is(child, "tr") {
                row_nodes.push(child);
            } else if is(child, "thead") || is(child, "tbody") || is(child, "tfoot") {
                row_nodes.extend(child.children().filter(|c| is(*c, "tr")));
            }
        }
        for tr in row_nodes {
            self.record_id(tr);
            let cells = tr
                .children()
                .filter(|c| is(*c, "td") || is(*c, "th"))
                .map(|cell| {
                    self.record_id(cell);
                    let mut content = Vec::new();
                    for (i, part) in cell.children().enumerate() {
                        // Block children of a cell are separated by line breaks.
                        if i > 0 && role(part) == Role::Block {
                            content.push(Inline::LineBreak);
                        }
                        self.inline(part, depth + 1, &mut content);
                    }
                    trim_start(&mut content);
                    trim_end(&mut content);
                    TableCell {
                        header: is(cell, "th"),
                        colspan: span(cell, "colspan"),
                        rowspan: span(cell, "rowspan"),
                        align: match cell.attribute("align").map(str::trim) {
                            Some(a) if a.eq_ignore_ascii_case("left") => Some(Align::Left),
                            Some(a) if a.eq_ignore_ascii_case("center") => Some(Align::Center),
                            Some(a) if a.eq_ignore_ascii_case("right") => Some(Align::Right),
                            _ => None,
                        },
                        content,
                    }
                })
                .collect();
            rows.push(TableRow { cells });
        }
        Table { rows }
    }

    /// The inline content of `node`, trimmed.
    fn inlines(&mut self, node: Node<'_, '_>, depth: usize) -> Vec<Inline> {
        let mut out = Vec::new();
        for child in node.children() {
            self.inline(child, depth, &mut out);
        }
        trim_start(&mut out);
        trim_end(&mut out);
        out
    }

    /// Converts one node at inline level; block elements inside are flattened.
    fn inline(&mut self, node: Node<'_, '_>, depth: usize, out: &mut Vec<Inline>) {
        if node.is_text() {
            push_text(out, node.text().unwrap_or_default());
            return;
        }
        if !node.is_element() || role(node) == Role::Skip {
            return;
        }
        if depth > MAX_DEPTH {
            push_text(out, &text_of(node));
            return;
        }
        self.record_id(node);
        if has_type(node, &["pagebreak", "doc-pagebreak"]) {
            return;
        }
        let name = node.tag_name().name().to_ascii_lowercase();
        let wrap = |this: &mut Self, make: fn(Vec<Inline>) -> Inline, out: &mut Vec<Inline>| {
            let mut children = Vec::new();
            for child in node.children() {
                this.inline(child, depth + 1, &mut children);
            }
            if !children.is_empty() {
                out.push(make(children));
            }
        };
        match name.as_str() {
            "em" | "i" | "cite" | "dfn" | "var" => wrap(self, Inline::Emphasis, out),
            "strong" | "b" => wrap(self, Inline::Strong, out),
            "s" | "strike" | "del" => wrap(self, Inline::Strikethrough, out),
            "sub" => wrap(self, Inline::Subscript, out),
            "sup" => wrap(self, Inline::Superscript, out),
            "code" | "kbd" | "samp" | "tt" => wrap(self, Inline::Code, out),
            "br" => {
                out.push(Inline::LineBreak);
                // A repaired document may have content inside `<br>`.
                for child in node.children() {
                    self.inline(child, depth + 1, out);
                }
            }
            "img" => {
                if let Some(image) = self.image_ref(node, "src") {
                    out.push(Inline::Image(image));
                }
            }
            "a" => {
                let mut children = Vec::new();
                for child in node.children() {
                    self.inline(child, depth + 1, &mut children);
                }
                let href = node.attribute("href").map(str::trim).unwrap_or_default();
                let target = if href.is_empty() {
                    None
                } else if has_scheme(href) {
                    Some(LinkTarget::Url(href.to_owned()))
                } else {
                    resolve(&self.doc, href)
                        .map(|(path, fragment)| LinkTarget::Anchor(key(&path, fragment.as_deref())))
                };
                match target {
                    Some(target) if !children.is_empty() => out.push(Inline::Link {
                        target,
                        note: has_type(node, &["noteref", "doc-noteref"]),
                        children,
                    }),
                    _ => extend_merged(out, children),
                }
            }
            _ => {
                // Spans and other inline elements, and blocks inside inline content.
                for child in node.children() {
                    self.inline(child, depth + 1, out);
                }
            }
        }
    }

    /// Inline content of a `<pre>`: whitespace and line breaks kept.
    fn pre_inline(&mut self, node: Node<'_, '_>, depth: usize, out: &mut Vec<Inline>) {
        if node.is_text() {
            let text = node.text().unwrap_or_default();
            if let Some(Inline::Text(previous)) = out.last_mut() {
                previous.push_str(text);
            } else if !text.is_empty() {
                out.push(Inline::Text(text.to_owned()));
            }
            return;
        }
        if !node.is_element() || role(node) == Role::Skip {
            return;
        }
        self.record_id(node);
        if is(node, "br") {
            push_raw(out, "\n");
            return;
        }
        let mut children = Vec::new();
        if depth > MAX_DEPTH {
            push_raw(&mut children, &text_of(node));
        } else {
            for child in node.children() {
                self.pre_inline(child, depth + 1, &mut children);
            }
        }
        if children.is_empty() {
            return;
        }
        let name = node.tag_name().name().to_ascii_lowercase();
        match name.as_str() {
            "em" | "i" => out.push(Inline::Emphasis(children)),
            "strong" | "b" => out.push(Inline::Strong(children)),
            _ => {
                for child in children {
                    match child {
                        Inline::Text(text) => push_raw(out, &text),
                        other => out.push(other),
                    }
                }
            }
        }
    }

    /// The image an element refers to by `attribute` (any namespace), if it is a
    /// usable raster image.
    fn image_ref(&mut self, node: Node<'_, '_>, attribute: &str) -> Option<ImageRef> {
        let href = node
            .attributes()
            .find(|a| a.name() == attribute)
            .map(|a| a.value().trim())?;
        let (path, _) = resolve(&self.doc, href)?;
        if !self.images.contains_key(&path) {
            if self.bad_images.contains(&path) || !self.resources.usable(&path) {
                return None;
            }
            let image = match self.read(&path) {
                Ok(Some(data)) => sniff_image_mime(&data).map(|mime| Image {
                    mime: mime.to_owned(),
                    data,
                }),
                Ok(None) => None,
                Err(e) => {
                    tracing::debug!(error = ?e.to_string(), "skipping an image");
                    None
                }
            };
            match image {
                Some(image) => {
                    self.images.insert(path.clone(), image);
                }
                None => {
                    self.bad_images.insert(path);
                    return None;
                }
            }
        }
        let text = |name: &str| {
            node.attribute(name)
                .map(normalize_space)
                .filter(|t| !t.is_empty())
        };
        Some(ImageRef {
            id: path,
            alt: text("alt"),
            title: text("title"),
        })
    }

    /// Rewrites link targets to block anchors, marks links into the notes body as
    /// note references, turns links that lead nowhere into text, and clears anchors
    /// no link points to.
    fn resolve_links(&self, bodies: &mut [Body]) {
        let mut notes = HashSet::new();
        for body in bodies.iter().skip(1) {
            collect_anchors(&body.section, &mut notes);
        }
        let mut used = HashSet::new();
        for body in bodies.iter_mut() {
            for_each_block_mut(&mut body.section, &mut |block| {
                for inlines in inline_lists_mut(&mut block.kind) {
                    rewrite(inlines, &self.aliases, &notes, &mut used);
                }
            });
        }
        for body in bodies.iter_mut() {
            for_each_block_mut(&mut body.section, &mut |block| {
                if block.anchor.as_ref().is_some_and(|a| !used.contains(a)) {
                    block.anchor = None;
                }
            });
        }
    }
}

/// Appends text to the last text inline without any whitespace handling.
fn push_raw(out: &mut Vec<Inline>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Inline::Text(previous)) = out.last_mut() {
        previous.push_str(text);
    } else {
        out.push(Inline::Text(text.to_owned()));
    }
}

fn rewrite(
    inlines: &mut Vec<Inline>,
    aliases: &HashMap<String, String>,
    notes: &HashSet<String>,
    used: &mut HashSet<String>,
) {
    let old = std::mem::take(inlines);
    for inline in old {
        match inline {
            Inline::Link {
                target: LinkTarget::Anchor(key),
                note,
                mut children,
            } => {
                rewrite(&mut children, aliases, notes, used);
                match aliases.get(&key) {
                    Some(anchor) => {
                        used.insert(anchor.clone());
                        inlines.push(Inline::Link {
                            note: note || notes.contains(anchor),
                            target: LinkTarget::Anchor(anchor.clone()),
                            children,
                        });
                    }
                    None => extend_merged(inlines, children),
                }
            }
            mut other => {
                if let Some(children) = formatting_children(&mut other) {
                    rewrite(children, aliases, notes, used);
                }
                // A note reference is raised by the reader already: `<sup>` around it
                // would raise it twice.
                if let Inline::Superscript(children) = &mut other
                    && let [Inline::Link { note: true, .. }] = children.as_slice()
                {
                    inlines.append(children);
                    continue;
                }
                inlines.push(other);
            }
        }
    }
}

fn formatting_children(inline: &mut Inline) -> Option<&mut Vec<Inline>> {
    match inline {
        Inline::Emphasis(children)
        | Inline::Strong(children)
        | Inline::Strikethrough(children)
        | Inline::Subscript(children)
        | Inline::Superscript(children)
        | Inline::Code(children)
        | Inline::Link { children, .. } => Some(children),
        Inline::Text(_) | Inline::Image(_) | Inline::LineBreak => None,
    }
}

/// The inline lists of a block (not of its nested blocks).
fn inline_lists_mut(kind: &mut BlockKind) -> Vec<&mut Vec<Inline>> {
    match kind {
        BlockKind::Paragraph(inlines)
        | BlockKind::Subtitle(inlines)
        | BlockKind::Verse(inlines)
        | BlockKind::TextAuthor(inlines)
        | BlockKind::Preformatted(inlines) => vec![inlines],
        BlockKind::Table(table) => table
            .rows
            .iter_mut()
            .flat_map(|row| row.cells.iter_mut().map(|cell| &mut cell.content))
            .collect(),
        _ => Vec::new(),
    }
}

/// The nested block lists of a block.
fn children_mut(kind: &mut BlockKind) -> Vec<&mut Vec<Block>> {
    match kind {
        BlockKind::Epigraph(blocks)
        | BlockKind::Cite(blocks)
        | BlockKind::Annotation(blocks)
        | BlockKind::ListItem(blocks)
        | BlockKind::List { items: blocks, .. } => vec![blocks],
        BlockKind::Poem { title, blocks } | BlockKind::Stanza { title, blocks } => {
            vec![title, blocks]
        }
        _ => Vec::new(),
    }
}

fn for_each_block_mut(section: &mut Section, f: &mut impl FnMut(&mut Block)) {
    fn block(b: &mut Block, f: &mut impl FnMut(&mut Block)) {
        f(b);
        for list in children_mut(&mut b.kind) {
            for child in list {
                block(child, f);
            }
        }
    }
    for b in section.title.iter_mut().chain(&mut section.blocks) {
        block(b, f);
    }
    for child in &mut section.children {
        for_each_block_mut(child, f);
    }
}

fn collect_anchors(section: &Section, out: &mut HashSet<String>) {
    for b in section.title.iter().chain(&section.blocks) {
        b.walk(|b| {
            if let Some(anchor) = &b.anchor {
                out.insert(anchor.clone());
            }
        });
    }
    for child in &section.children {
        collect_anchors(child, out);
    }
}

fn collect_images(inlines: &mut [Inline], used: &mut HashSet<String>) {
    for inline in inlines {
        if let Inline::Image(image) = inline {
            used.insert(image.id.clone());
        } else if let Some(children) = formatting_children(inline) {
            collect_images(children, used);
        }
    }
}

fn has_block_child(node: Node<'_, '_>) -> bool {
    node.children().any(|c| role(c) == Role::Block)
}

/// Whether inline content is only whitespace (no-break spaces included) and line
/// breaks.
fn is_blank(inlines: &[Inline]) -> bool {
    inlines.iter().all(|inline| match inline {
        Inline::Text(text) => text.chars().all(char::is_whitespace),
        Inline::LineBreak => true,
        Inline::Image(_) => false,
        other => {
            let mut other = other.clone();
            formatting_children(&mut other).is_none_or(|c| is_blank(c))
        }
    })
}

/// Whether inline content is images and whitespace only.
fn only_images(inlines: &[Inline]) -> bool {
    inlines.iter().any(|i| matches!(i, Inline::Image(_)))
        && inlines.iter().all(|inline| match inline {
            Inline::Image(_) | Inline::LineBreak => true,
            Inline::Text(text) => text.chars().all(char::is_whitespace),
            _ => false,
        })
}

/// All text of `node`.
fn text_of(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A `colspan`/`rowspan` value, clamped to 1..=1000 (1 if missing or invalid).
fn span(node: Node<'_, '_>, name: &str) -> u32 {
    node.attribute(name)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(1, |n| n.clamp(1, 1000))
}
