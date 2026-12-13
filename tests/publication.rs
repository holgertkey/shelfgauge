//! The publication format: building, sealing and opening publications, and the key
//! property that a device decoding a publication renders exactly what the server
//! renders.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use shelfgauge::annotations::text::{BookText, rendered_text};
use shelfgauge::config::{ImageMode, ReaderConfig, SplitMode};
use shelfgauge::format::epub::EpubParser;
use shelfgauge::format::fb2::Fb2Parser;
use shelfgauge::format::html::HtmlParser;
use shelfgauge::format::model::{
    Block, BlockId, BlockKind, Body, BookContent, Image, ImageRef, Inline, LinkTarget, Section,
    Table, TableCell, TableRow,
};
use shelfgauge::format::txt::TxtParser;
use shelfgauge::format::{BookParser, run_with_parser_stack};
use shelfgauge::publication::format::{
    BlobPath, Envelope, FORMAT_VERSION, FormatError, HEADER_LEN, KeyHeader, LIBRARY_SCOPE,
    Manifest, PartBlob, PublicationId, TAG_LEN, assemble, bucket, pad,
};
use shelfgauge::publication::{
    BookInfo, BookKey, OpenError, PublishError, build, compress, encrypt_padded, inflate, open,
};
use shelfgauge::render::html::{ReaderLinks, render_part, render_toc, render_toc_entries};
use shelfgauge::render::outline::part_progress;
use shelfgauge::render::split::split;

/// The plaintext limit used when opening blobs in these tests.
const LIMIT: u64 = 64 << 20;

struct Links;

impl ReaderLinks for Links {
    fn block(&self, part: usize, id: BlockId) -> String {
        format!("/book/1/read?part={}#{id}", part + 1)
    }

    fn image(&self, id: &str) -> String {
        format!("/book/1/image/{id}")
    }
}

/// Links that note the ids of the images the renderer asks for.
#[derive(Default)]
struct Recording(std::cell::RefCell<std::collections::BTreeSet<String>>);

impl ReaderLinks for Recording {
    fn block(&self, _: usize, _: BlockId) -> String {
        String::new()
    }

    fn image(&self, id: &str) -> String {
        self.0.borrow_mut().insert(id.to_owned());
        String::new()
    }
}

/// The ids of the images the rendered text of `content` shows.
fn rendered_images(content: &BookContent) -> std::collections::BTreeSet<String> {
    let config = ReaderConfig::default();
    let parts = split(content, &config);
    let links = Recording::default();
    for index in 0..parts.len() {
        render_part(content, &parts, index, &links);
    }
    links.0.into_inner()
}

/// Every synthetic book and fixture, parsed (`html_saved_page` is not a book).
fn books() -> Vec<(&'static str, BookContent, Option<Image>)> {
    run_with_parser_stack(|| {
        let fixture = |name: &str| {
            std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fb2")
                    .join(name),
            )
            .unwrap()
        };
        let parse = |parser: &dyn BookParser, data: &[u8]| {
            let cover = parser.parse_metadata(data).unwrap().cover;
            (parser.parse_content(data).unwrap(), cover)
        };
        let mut books = Vec::new();
        for name in ["full.fb2", "minimal.fb2", "unbalanced.fb2"] {
            let (content, cover) = parse(&Fb2Parser, &fixture(name));
            books.push((name, content, cover));
        }
        for (name, data) in [("epub3", common::epub3()), ("epub2", common::epub2())] {
            let (content, cover) = parse(&EpubParser, &data);
            books.push((name, content, cover));
        }
        for (name, text) in [
            ("txt_libru", common::txt_libru()),
            ("txt_gutenberg", common::txt_gutenberg()),
        ] {
            let (content, cover) = parse(&TxtParser, text.as_bytes());
            books.push((name, content, cover));
        }
        for (name, html) in [
            ("html_tag_soup", common::html_tag_soup()),
            ("html_libru", common::html_libru()),
            ("html_gutenberg", common::html_gutenberg()),
        ] {
            let (content, cover) = parse(&HtmlParser, html.as_bytes());
            books.push((name, content, cover));
        }
        books
    })
}

fn configs() -> Vec<ReaderConfig> {
    let config = |split, section_depth, part_size, max_part_size| ReaderConfig {
        split,
        section_depth,
        part_size,
        max_part_size,
        ..ReaderConfig::default()
    };
    vec![
        ReaderConfig::default(),
        config(SplitMode::None, 1, 50_000, 0),
        config(SplitMode::Section, 2, 50_000, 0),
        config(SplitMode::Section, 1, 50_000, 200),
        config(SplitMode::Size, 1, 300, 0),
        config(SplitMode::Size, 1, 1, 0),
    ]
}

fn info() -> BookInfo {
    BookInfo {
        title: "Book".into(),
        authors: vec!["A. Author".into()],
        series: vec!["Series #2".into()],
        language: Some("en_GB".into()),
        drm: None,
        content_key: vec![7; 16],
    }
}

fn id() -> PublicationId {
    PublicationId::new([0x5a; 16])
}

/// Seals `publication` and opens every blob again, as a device would.
fn round_trip(
    content: &BookContent,
    cover: Option<&Image>,
    config: &ReaderConfig,
) -> (Manifest, Vec<PartBlob>, Vec<Vec<u8>>) {
    round_trip_with(content, cover, config, ImageMode::Original)
}

/// [`round_trip`] with the images as `mode` says.
fn round_trip_with(
    content: &BookContent,
    cover: Option<&Image>,
    config: &ReaderConfig,
    mode: ImageMode,
) -> (Manifest, Vec<PartBlob>, Vec<Vec<u8>>) {
    let publication = build(&info(), content, cover, config, mode).unwrap();
    let key = BookKey::generate().unwrap();
    let sealed = publication.seal(&id(), &key, &[]).unwrap();
    let opened: BTreeMap<String, Vec<u8>> = sealed
        .iter()
        .map(|(path, blob)| {
            (
                path.to_string(),
                open(&id(), &key, *path, blob, LIMIT).unwrap(),
            )
        })
        .collect();
    let manifest = Manifest::decode(&opened["manifest"]).unwrap();
    let parts: Vec<PartBlob> = (0..manifest.parts.len())
        .map(|n| PartBlob::decode(&opened[&format!("p/{n}")]).unwrap())
        .collect();
    let images = (0..manifest.images.len())
        .map(|n| opened[&format!("i/{n}")].clone())
        .collect();
    assert_eq!(sealed.len(), 1 + parts.len() + manifest.images.len());
    (manifest, parts, images)
}

#[test]
fn decoded_publications_render_exactly_as_the_server() {
    // Links between parts (text → notes and back) must have been tried.
    let mut cross_part_links = 0;
    for (name, content, cover) in books() {
        let full = BookText::new(&content);
        for config in configs() {
            let (manifest, blobs, _) = round_trip(&content, cover.as_ref(), &config);
            let parts = split(&content, &config);
            let what = format!("{name}, {config:?}");
            assert_eq!(manifest.split(), parts, "{what}");
            assert_eq!(
                manifest.block_count as usize,
                content.block_count(),
                "{what}"
            );
            for (index, blob) in blobs.iter().enumerate() {
                cross_part_links += blob
                    .anchors
                    .iter()
                    .filter(|(_, id)| !parts[index].contains(*id))
                    .count();
                assert_eq!(
                    blob.render(&manifest.split(), index, &Links),
                    render_part(&content, &parts, index, &Links),
                    "{what}, part {index}"
                );
                assert_eq!(
                    render_toc_entries(&manifest.toc, &manifest.split(), index, &Links),
                    render_toc(&content, &parts, index, &Links),
                    "{what}, contents at part {index}"
                );
                assert_eq!(
                    manifest.parts[index].progress,
                    part_progress(&full, &parts, index),
                    "{what}, progress of part {index}"
                );
                // The text that annotation offsets count in, block by block.
                for body in &blob.bodies {
                    let mut blocks = Vec::new();
                    collect(&body.body.section, &mut blocks);
                    for (id, text) in blocks {
                        assert_eq!(full.text(id), Some(text.as_str()), "{what}, {id}");
                    }
                }
            }
        }
    }
    assert!(cross_part_links > 10, "{cross_part_links}");
}

/// The links of the hub's reader (`shelfgauge_wasm`): other parts of the same page,
/// images without a URL.
struct HubLinks;

impl ReaderLinks for HubLinks {
    fn block(&self, part: usize, id: BlockId) -> String {
        format!("?part={}#{id}", part + 1)
    }

    fn image(&self, _: &str) -> String {
        String::new()
    }
}

#[test]
fn the_reader_app_renders_exactly_as_the_server() {
    for (name, content, cover) in books() {
        for config in configs() {
            let (manifest, blobs, _) = round_trip(&content, cover.as_ref(), &config);
            let parts = split(&content, &config);
            let what = format!("{name}, {config:?}");
            let mut book = shelfgauge_wasm::book::Book::open(&manifest.encode()).unwrap();
            assert_eq!(book.part_count(), parts.len(), "{what}");
            for (index, blob) in blobs.iter().enumerate() {
                assert!(book.render_part(index).is_err(), "{what}: not loaded yet");
                book.add_part(index, &blob.encode()).unwrap();
                assert_eq!(
                    book.render_part(index).unwrap(),
                    render_part(&content, &parts, index, &HubLinks),
                    "{what}, part {index}"
                );
                assert_eq!(
                    book.render_toc(index),
                    render_toc(&content, &parts, index, &HubLinks),
                    "{what}, contents at part {index}"
                );
            }
            assert!(book.add_part(parts.len(), &[]).is_err(), "{what}");
            let summary: serde_json::Value = serde_json::from_str(&book.summary()).unwrap();
            assert_eq!(summary["title"], "Book", "{what}");
            assert_eq!(summary["lang"], "en-GB", "{what}");
            assert_eq!(summary["content_key"], "BwcHBwcHBwcHBwcHBwcHBw", "{what}");
            assert_eq!(
                summary["parts"].as_array().unwrap().len(),
                parts.len(),
                "{what}"
            );
        }
    }
}

/// Every block of `section` with its rendered text.
fn collect(section: &shelfgauge::format::model::Section, out: &mut Vec<(BlockId, String)>) {
    for block in section.title.iter().chain(&section.blocks) {
        block.walk(|b| out.push((b.id, rendered_text(b))));
    }
    for child in &section.children {
        collect(child, out);
    }
}

#[test]
fn all_parts_of_a_publication_give_the_book_text_again() {
    for (name, content, cover) in books() {
        let full = BookText::new(&content);
        for config in configs() {
            let (manifest, blobs, images) = round_trip(&content, cover.as_ref(), &config);
            let images: BTreeMap<String, Image> = manifest
                .images
                .iter()
                .zip(images)
                .filter(|(info, _)| !info.id.is_empty())
                .map(|(info, data)| {
                    let image = Image {
                        mime: info.mime.clone(),
                        data,
                    };
                    (info.id.clone(), image)
                })
                .collect();
            let book = assemble(blobs, images, manifest.block_count).unwrap();
            assert_eq!(book.blocks(), content.blocks(), "{name}, {config:?}");
            let text = BookText::new(&book);
            assert_eq!(text.flat(), full.flat(), "{name}");
            assert_eq!(text.leaves(), full.leaves(), "{name}");
            for (id, image) in book.images() {
                assert_eq!(
                    &content.images()[id].data,
                    &image.data,
                    "{name}, image {id}"
                );
            }
        }
    }
}

#[test]
fn the_manifest_carries_the_book_and_its_images() {
    let books = books();
    let (_, content, cover) = books.iter().find(|(n, ..)| *n == "full.fb2").unwrap();
    let (manifest, _, images) = round_trip(content, cover.as_ref(), &ReaderConfig::default());
    assert_eq!(manifest.title, "Book");
    assert_eq!(manifest.authors, ["A. Author"]);
    assert_eq!(manifest.series, ["Series #2"]);
    assert_eq!(manifest.language.as_deref(), Some("en-GB"));
    assert_eq!(manifest.content_key, vec![7; 16]);
    assert!(!manifest.toc.is_empty());
    // Every image the text shows has an image blob, and only these.
    let shown = rendered_images(content);
    assert!(!shown.is_empty(), "the full fixture shows images");
    for (id, image) in content.images() {
        match manifest.image_index(id) {
            Some(n) => {
                assert!(shown.contains(id), "{id} is not shown but published");
                assert_eq!(images[n as usize], image.data);
                assert_eq!(manifest.images[n as usize].mime, image.mime);
            }
            None => assert!(!shown.contains(id), "{id} is shown but not published"),
        }
    }
    assert_eq!(manifest.images.len(), images.len());
}

#[test]
fn every_book_publishes_exactly_the_images_its_text_shows() {
    // `build` finds them by walking the model; the renderer is the reference.
    for (name, content, cover) in books() {
        let shown = rendered_images(&content);
        let publication = build(
            &info(),
            &content,
            cover.as_ref(),
            &ReaderConfig::default(),
            ImageMode::Original,
        )
        .unwrap();
        let published: std::collections::BTreeSet<String> = publication
            .manifest
            .images
            .iter()
            .map(|i| i.id.clone())
            .collect();
        let expected: std::collections::BTreeSet<String> = content
            .images()
            .iter()
            .filter(|(id, image)| {
                shown.contains(*id) && shelfgauge::cache::covers::known_mime(&image.mime).is_some()
            })
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(published, expected, "{name}");
        assert_eq!(publication.images.len(), published.len(), "{name}");
    }
}

#[test]
fn a_cover_the_text_does_not_show_is_not_published() {
    // A cover of its own (an FB2 coverpage, an EPUB cover outside the text).
    let content = BookContent::new(vec![Body::main(paragraph_section("Text"))], BTreeMap::new());
    let cover = Image {
        mime: "image/png".into(),
        data: common::PNG.to_vec(),
    };
    let publication = build(
        &info(),
        &content,
        Some(&cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    assert!(publication.images.is_empty());
    assert!(publication.manifest.images.is_empty());
    assert_eq!(publication.manifest.cover, None);

    // A cover among the book's images that the text does not show (an EPUB's cover
    // image behind an SVG cover page): left out too.
    let mut images = BTreeMap::new();
    images.insert(
        "cover.png".to_owned(),
        Image {
            mime: "image/png".into(),
            data: common::PNG.to_vec(),
        },
    );
    let content = BookContent::new(vec![Body::main(paragraph_section("Text"))], images);
    let cover = content.images()["cover.png"].clone();
    let publication = build(
        &info(),
        &content,
        Some(&cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    assert!(publication.images.is_empty());
    assert!(publication.manifest.images.is_empty());
    assert_eq!(publication.manifest.cover, None);
}

/// A section with one paragraph of `text`.
fn paragraph_section(text: &str) -> Section {
    Section {
        blocks: vec![Block::new(BlockKind::Paragraph(vec![Inline::Text(
            text.into(),
        )]))],
        ..Section::default()
    }
}

#[test]
fn only_images_the_text_shows_are_published() {
    let image_ref = |id: &str| ImageRef {
        id: id.into(),
        ..ImageRef::default()
    };
    let png = |n: u8| Image {
        mime: "image/png".into(),
        data: [common::PNG, &[n]].concat(),
    };
    let images: BTreeMap<String, Image> = ["block", "cell", "verse", "note", "unused"]
        .iter()
        .enumerate()
        .map(|(n, id)| ((*id).to_owned(), png(n as u8)))
        .collect();
    let main = Section {
        title: vec![Block::new(BlockKind::Paragraph(vec![Inline::Text(
            "Title".into(),
        )]))],
        blocks: vec![
            Block::new(BlockKind::Image(image_ref("block"))),
            Block::new(BlockKind::Table(Table {
                rows: vec![TableRow {
                    cells: vec![TableCell {
                        content: vec![Inline::Strong(vec![Inline::Image(image_ref("cell"))])],
                        ..TableCell::default()
                    }],
                }],
            })),
            Block::new(BlockKind::Cite(vec![Block::new(BlockKind::Poem {
                title: Vec::new(),
                blocks: vec![Block::new(BlockKind::Stanza {
                    title: Vec::new(),
                    blocks: vec![Block::new(BlockKind::Verse(vec![Inline::Link {
                        target: LinkTarget::Url("https://example.org".into()),
                        note: false,
                        children: vec![Inline::Image(image_ref("verse"))],
                    }]))],
                })],
            })])),
        ],
        ..Section::default()
    };
    let notes = Section {
        blocks: vec![Block::new(BlockKind::Paragraph(vec![Inline::Image(
            image_ref("note"),
        )]))],
        ..Section::default()
    };
    let content = BookContent::new(vec![Body::main(main), Body::notes(notes)], images);
    let cover = png(4);
    let publication = build(
        &info(),
        &content,
        Some(&cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let published: Vec<&str> = publication
        .manifest
        .images
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(published, ["block", "cell", "note", "verse"]);
    assert_eq!(
        rendered_images(&content),
        published.iter().map(|id| (*id).to_owned()).collect()
    );
    assert_eq!(publication.images.len(), 4);
    assert_eq!(
        publication.manifest.cover, None,
        "the unused image as the cover"
    );

    // The cover as an image the text shows: published once, as that image.
    let cover = png(2);
    let publication = build(
        &info(),
        &content,
        Some(&cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    assert_eq!(publication.images.len(), 4);
    assert_eq!(publication.manifest.image_index("verse"), Some(3));
    assert_eq!(publication.manifest.cover, Some(3));
}

#[test]
fn only_raster_images_are_published() {
    let books = books();
    let (_, content, _) = books.iter().find(|(n, ..)| *n == "full.fb2").unwrap();
    let mut images = content.images().clone();
    images.insert(
        "evil".into(),
        Image {
            mime: "image/svg+xml".into(),
            data: b"<svg onload='alert(1)'/>".to_vec(),
        },
    );
    let content = BookContent::from_numbered(content.bodies().to_vec(), images).unwrap();
    let svg_cover = Image {
        mime: "image/svg+xml".into(),
        data: b"<svg/>".to_vec(),
    };
    let publication = build(
        &info(),
        &content,
        Some(&svg_cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    assert_eq!(publication.manifest.image_index("evil"), None);
    assert_eq!(publication.manifest.cover, None);
    assert!(
        publication
            .manifest
            .images
            .iter()
            .all(|i| i.mime != "image/svg+xml")
    );
}

#[test]
fn a_cover_that_is_also_an_image_of_the_text_is_stored_once() {
    let section = Section {
        blocks: vec![Block::new(BlockKind::Image(ImageRef {
            id: "cover.png".into(),
            ..ImageRef::default()
        }))],
        ..Section::default()
    };
    let content = BookContent::new(vec![Body::main(section)], {
        let mut images = BTreeMap::new();
        images.insert(
            "cover.png".into(),
            Image {
                mime: "image/png".into(),
                data: common::PNG.to_vec(),
            },
        );
        images
    });
    let cover = content.images()["cover.png"].clone();
    let publication = build(
        &info(),
        &content,
        Some(&cover),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    assert_eq!(publication.images.len(), 1);
    assert_eq!(publication.manifest.cover, Some(0));
    assert_eq!(publication.manifest.images[0].id, "cover.png");
}

#[test]
fn drm_protected_books_are_refused() {
    let content = run_with_parser_stack(|| {
        let data = common::epub3_drm();
        let metadata = EpubParser.parse_metadata(&data).unwrap();
        assert!(metadata.drm.is_some());
        let info = BookInfo {
            drm: metadata.drm,
            ..info()
        };
        (info, BookContent::default())
    });
    let (info, content) = content;
    let error = build(
        &info,
        &content,
        None,
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap_err();
    assert!(matches!(error, PublishError::Protected(_)));
    assert!(error.to_string().contains("cannot be published"), "{error}");
}

#[test]
fn blobs_open_only_with_their_key_publication_and_path() {
    let books = books();
    let (_, content, cover) = &books[0];
    let publication = build(
        &info(),
        content,
        cover.as_ref(),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let key = BookKey::generate().unwrap();
    let sealed = publication.seal(&id(), &key, &[]).unwrap();
    let (path, blob) = &sealed[1];
    assert_eq!(*path, BlobPath::Part(0));
    assert!(open(&id(), &key, *path, blob, LIMIT).is_ok());

    let other_key = BookKey::generate().unwrap();
    assert!(matches!(
        open(&id(), &other_key, *path, blob, LIMIT),
        Err(OpenError::Decrypt)
    ));
    let other_id = PublicationId::new([1; 16]);
    assert!(matches!(
        open(&other_id, &key, *path, blob, LIMIT),
        Err(OpenError::Decrypt)
    ));
    // A blob moved to another position does not open there.
    assert!(matches!(
        open(&id(), &key, BlobPath::Manifest, blob, LIMIT),
        Err(OpenError::Decrypt)
    ));
    let mut altered = blob.clone();
    *altered.last_mut().unwrap() ^= 1;
    assert!(matches!(
        open(&id(), &key, *path, &altered, LIMIT),
        Err(OpenError::Decrypt)
    ));
    // A rewritten version is refused, or fails the tag (it is part of the associated data).
    let mut future = blob.clone();
    future[..2].copy_from_slice(&7u16.to_be_bytes());
    let error = open(&id(), &key, *path, &future, LIMIT).unwrap_err();
    assert!(
        matches!(
            error,
            OpenError::Format(FormatError::UnsupportedVersion { found: 7, .. })
        ),
        "{error}"
    );
    assert!(error.to_string().contains("not supported"), "{error}");
    // Truncated blobs are errors, never panics.
    for len in [
        0,
        1,
        2,
        HEADER_LEN,
        HEADER_LEN + TAG_LEN - 1,
        HEADER_LEN + TAG_LEN,
        blob.len() - 1,
    ] {
        assert!(
            open(&id(), &key, *path, &blob[..len], LIMIT).is_err(),
            "{len}"
        );
    }
}

#[test]
fn each_seal_uses_a_fresh_nonce() {
    let books = books();
    let (_, content, cover) = &books[0];
    let publication = build(
        &info(),
        content,
        cover.as_ref(),
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let key = BookKey::generate().unwrap();
    let a = publication.seal(&id(), &key, &[]).unwrap();
    let b = publication.seal(&id(), &key, &[]).unwrap();
    for ((_, a), (_, b)) in a.iter().zip(&b) {
        assert_ne!(
            Envelope::parse(a).unwrap().nonce,
            Envelope::parse(b).unwrap().nonce
        );
    }
}

#[test]
fn inflating_stops_at_the_limit() {
    let zeros = compress(&vec![0u8; 1 << 20]);
    assert!(zeros.len() < 10_000);
    assert_eq!(inflate(&zeros, 1 << 20).unwrap().len(), 1 << 20);
    assert!(matches!(
        inflate(&zeros, 1000),
        Err(OpenError::TooLarge(1000))
    ));
    assert!(matches!(
        inflate(&[0xff; 32], LIMIT),
        Err(OpenError::Inflate(_))
    ));
}

#[test]
fn sealed_blobs_are_padded_to_a_bucket() {
    let books = books();
    for (name, content, cover) in &books {
        let config = ReaderConfig {
            split: SplitMode::Size,
            part_size: 2000,
            ..ReaderConfig::default()
        };
        let publication = build(
            &info(),
            content,
            cover.as_ref(),
            &config,
            ImageMode::Original,
        )
        .unwrap();
        let key = BookKey::generate().unwrap();
        for ((path, blob), (_, plain)) in publication
            .seal(&id(), &key, &[])
            .unwrap()
            .iter()
            .zip(publication.blobs())
        {
            let padded = blob.len() - HEADER_LEN - TAG_LEN;
            let compressed = compress(&plain).len();
            assert_eq!(padded, bucket(4 + compressed), "{name} {path}");
        }
    }
}

// Interop vectors: fixed key, nonce and padded plaintext → blob, so the browser side
// (WebCrypto, `DecompressionStream`) can be checked against what Rust writes. The
// encryption vector starts from the padded plaintext, after compression, so a
// compressor upgrade cannot change it; the inflate vector is separate.

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/publication")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// Compares `actual` with the committed vector file `name`; writes it instead with
/// `SHELFGAUGE_WRITE_VECTORS=1`.
fn check_vector(name: &str, actual: &serde_json::Value) {
    let path = vectors_dir().join(name);
    if std::env::var_os("SHELFGAUGE_WRITE_VECTORS").is_some() {
        std::fs::create_dir_all(vectors_dir()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(actual).unwrap() + "\n").unwrap();
    }
    let expected: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual, &expected,
        "{name} changed: the format is not compatible any more"
    );
}

#[test]
fn encryption_vector_is_stable() {
    let key = BookKey::new(std::array::from_fn(|i| i as u8));
    let id: PublicationId = "000102030405060708090a0b0c0d0e0f".parse().unwrap();
    let path = BlobPath::Part(3);
    let nonce: [u8; 12] = std::array::from_fn(|i| 0xa0 + i as u8);
    let padded = pad(b"shelfgauge publication vector: \xd0\xba\xd0\xbd\xd0\xb8\xd0\xb3\xd0\xb0");
    // Any blob may carry a header; only manifests do (see `publication.json`).
    let header = br#"{"header":"authenticated, not encrypted"}"#;
    let blob = encrypt_padded(&id, &key, path, header, &padded, nonce);
    check_vector(
        "encryption.json",
        &serde_json::json!({
            "description": "AES-256-GCM of a padded blob: blob = version u16 BE || header length u16 BE || header || nonce || ciphertext || tag; associated data = version u16 BE || publication id || path (UTF-8) || 0 || header",
            "key": hex(key.as_bytes()),
            "publication_id": id.to_string(),
            "path": path.to_string(),
            "format_version": FORMAT_VERSION,
            "header": hex(header),
            "nonce": hex(&nonce),
            "associated_data": hex(&shelfgauge::publication::format::associated_data(FORMAT_VERSION, &id, path, header)),
            "padded_plaintext": hex(&padded),
            "blob": hex(&blob),
        }),
    );
    // And it opens (the padded plaintext is not deflate data, so open stops there).
    let vector: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(vectors_dir().join("encryption.json")).unwrap(),
    )
    .unwrap();
    let blob = unhex(vector["blob"].as_str().unwrap());
    assert!(matches!(
        open(&id, &key, path, &blob, LIMIT),
        Err(OpenError::Inflate(_))
    ));
}

#[test]
fn inflate_vector_is_stable() {
    // A deflate stream written once by this crate; a newer compressor may write other
    // bytes, but every inflater must read these.
    let plain = "Глава 1. It was a dark and stormy night; the rain fell in torrents. ".repeat(4);
    let path = vectors_dir().join("inflate.json");
    if std::env::var_os("SHELFGAUGE_WRITE_VECTORS").is_some() {
        check_vector(
            "inflate.json",
            &serde_json::json!({
                "description": "raw deflate (RFC 1951, no zlib header): DecompressionStream('deflate-raw')",
                "deflate_raw": hex(&compress(plain.as_bytes())),
                "plaintext_utf8": plain,
            }),
        );
    }
    let vector: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(vector["plaintext_utf8"], plain.as_str());
    let data = unhex(vector["deflate_raw"].as_str().unwrap());
    assert_eq!(inflate(&data, LIMIT).unwrap(), plain.as_bytes());
}

#[test]
fn a_whole_sealed_publication_vector_opens() {
    // A complete small publication sealed with fixed nonces: the device side checks
    // that it decodes manifest and parts from these exact bytes. Written from the
    // current parser's output; after a model change (a new format version) regenerate
    // it with `SHELFGAUGE_WRITE_VECTORS=1`.
    let content = run_with_parser_stack(|| {
        HtmlParser
            .parse_content(common::html_tag_soup().as_bytes())
            .unwrap()
    });
    let key = BookKey::new([0x42; 32]);
    let id: PublicationId = "ffeeddccbbaa99887766554433221100".parse().unwrap();
    // The manifest's header: the book key sealed under generation 3 of the key of
    // library `0f…0f` (a record of kind `book_key`, id = the publication id).
    let library_key = shelfgauge::hub_client::keys::AccountKey::new([0x24; 32]);
    let sealed_key = shelfgauge::hub_client::keys::encrypt_record(
        &library_key,
        "book_key",
        &id.to_string(),
        key.as_bytes(),
        [0x5c; 12],
    );
    let header = KeyHeader {
        library: "0f".repeat(16),
        key_scope: LIBRARY_SCOPE.into(),
        key_owner: "0f".repeat(16),
        key_id: 3,
        book_key: URL_SAFE_NO_PAD.encode(&sealed_key),
    }
    .encode();
    let publication = build(
        &info(),
        &content,
        None,
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let path = vectors_dir().join("publication.json");
    if std::env::var_os("SHELFGAUGE_WRITE_VECTORS").is_some() {
        let blobs: serde_json::Map<String, serde_json::Value> = publication
            .blobs()
            .into_iter()
            .enumerate()
            .map(|(n, (path, plain))| {
                let nonce: [u8; 12] = std::array::from_fn(|i| (n * 16 + i) as u8);
                let header = if path == BlobPath::Manifest {
                    &header[..]
                } else {
                    &[]
                };
                let blob = encrypt_padded(&id, &key, path, header, &pad(&compress(&plain)), nonce);
                (path.to_string(), hex(&blob).into())
            })
            .collect();
        check_vector(
            "publication.json",
            &serde_json::json!({
                "description": "a sealed publication of the html_tag_soup test page; the manifest's header holds the book key sealed under the library key",
                "key": hex(key.as_bytes()),
                "library_key": hex(library_key.as_bytes()),
                "publication_id": id.to_string(),
                "blobs": blobs,
            }),
        );
    }
    let vector: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let blob = |path: &str| unhex(vector["blobs"][path].as_str().unwrap());
    // The book key comes out of the manifest's header with the library key alone.
    let manifest_blob = blob("manifest");
    let envelope = shelfgauge::publication::format::Envelope::parse(&manifest_blob).unwrap();
    let parsed = KeyHeader::decode(envelope.header).unwrap();
    assert_eq!(
        (parsed.key_scope.as_str(), parsed.key_id),
        (LIBRARY_SCOPE, 3)
    );
    let opened = shelfgauge::hub_client::keys::open_record(
        &library_key,
        "book_key",
        &id.to_string(),
        &URL_SAFE_NO_PAD.decode(&parsed.book_key).unwrap(),
    )
    .unwrap();
    assert_eq!(opened, key.as_bytes());
    let manifest =
        Manifest::decode(&open(&id, &key, BlobPath::Manifest, &manifest_blob, LIMIT).unwrap())
            .unwrap();
    assert_eq!(manifest.title, "Book");
    let parts = (0..manifest.parts.len()).map(|n| {
        let path = BlobPath::Part(n as u32);
        PartBlob::decode(&open(&id, &key, path, &blob(&path.to_string()), LIMIT).unwrap()).unwrap()
    });
    let book = assemble(parts, BTreeMap::new(), manifest.block_count).unwrap();
    assert!(!BookText::new(&book).flat().is_empty());
}

#[test]
fn the_reader_app_rendering_vector_is_stable() {
    // What the WASM reader must render for `publication.json` (the browser check
    // compares byte for byte): every part and the contents at every part.
    let vector: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(vectors_dir().join("publication.json")).unwrap(),
    )
    .unwrap();
    let key = BookKey::new([0x42; 32]);
    let id: PublicationId = vector["publication_id"].as_str().unwrap().parse().unwrap();
    let blob = |path: BlobPath| {
        let sealed = unhex(vector["blobs"][path.to_string()].as_str().unwrap());
        open(&id, &key, path, &sealed, LIMIT).unwrap()
    };
    let mut book = shelfgauge_wasm::book::Book::open(&blob(BlobPath::Manifest)).unwrap();
    let mut parts = Vec::new();
    let mut toc = Vec::new();
    for n in 0..book.part_count() {
        book.add_part(n, &blob(BlobPath::Part(n as u32))).unwrap();
        parts.push(book.render_part(n).unwrap());
        toc.push(book.render_toc(n));
    }
    // The same as the server renders the book with the reader app's links.
    let content = run_with_parser_stack(|| {
        HtmlParser
            .parse_content(common::html_tag_soup().as_bytes())
            .unwrap()
    });
    let split_parts = split(&content, &ReaderConfig::default());
    for (n, html) in parts.iter().enumerate() {
        assert_eq!(html, &render_part(&content, &split_parts, n, &HubLinks));
    }

    // The whole book's text: quotes, positions, lists and search as on the instance.
    assert!(book.load_text().is_ok());
    let full = BookText::new(&content);
    let b = |n| BlockId::new(n).unwrap();
    let anchor = shelfgauge::annotations::anchor::Anchor {
        start_block: b(2),
        start_offset: 6,
        end_block: b(2),
        end_offset: 20,
    };
    let quote = book.quote(&anchor).unwrap();
    let expected = shelfgauge::annotations::anchor::quote(&full, &anchor).unwrap();
    assert_eq!(
        (&quote.text, &quote.prefix, &quote.suffix),
        (&expected.text, &expected.prefix, &expected.suffix)
    );
    assert_eq!(quote.section_title.as_deref(), full.section_title(b(2)));
    let bookmark = book.bookmark(b(3), 0).unwrap();
    assert!(bookmark.text.is_empty() && !bookmark.suffix.is_empty());
    let position = book.position(b(3)).unwrap().unwrap();
    assert_eq!(Some(position.progress), full.progress(b(3)));
    assert_eq!(book.resume(b(3), &position.suffix), Some(b(3)));
    assert_eq!(
        book.resume(b(3), "not there"),
        Some(b(3)),
        "the block, if not found elsewhere"
    );
    let records: Vec<shelfgauge_wasm::book::AnnotationRecord> =
        serde_json::from_value(serde_json::json!([
            { "id": "0f8fad5b-d9cb-469f-a165-70867728950e", "start_block": 2, "start_offset": 6,
              "end_block": 2, "end_offset": 20, "text": quote.text, "prefix": quote.prefix,
              "suffix": quote.suffix, "section_title": quote.section_title, "note": "a <note>",
              "created_at": 1 },
            { "id": "7c9e6679-7425-40de-944b-e07fc1f90ae7", "start_block": 3, "start_offset": 0,
              "end_block": 3, "end_offset": 0, "text": "", "prefix": "",
              "suffix": bookmark.suffix, "section_title": bookmark.section_title, "note": null,
              "created_at": 2 },
            { "id": "a lost one", "start_block": 9999, "start_offset": 0,
              "end_block": 9999, "end_offset": 0, "text": "gone", "prefix": "",
              "suffix": "", "section_title": null, "note": null, "created_at": 3 },
        ]))
        .unwrap();
    let lists = book.lists(&records).unwrap();
    assert!(
        lists.contains(r#"<div class="annotation-lists">"#),
        "{lists}"
    );
    assert!(lists.contains("a &#60;note&#62;"), "{lists}");
    assert!(
        lists.contains(r#"action="?delete=0f8fad5b-d9cb-469f-a165-70867728950e""#),
        "{lists}"
    );
    assert!(
        lists.contains(r#"action="?note=0f8fad5b-d9cb-469f-a165-70867728950e""#),
        "the quote's note form: {lists}"
    );
    assert!(
        lists.contains(r#"action="?note=7c9e6679-7425-40de-944b-e07fc1f90ae7""#),
        "a bookmark's note form (a note makes it a note on its place): {lists}"
    );
    assert!(
        lists.contains(r#"<span class="bookmark-name">Bookmark 1 · "#),
        "numbered, with its place in the book: {lists}"
    );
    assert!(
        lists.contains(r#"placeholder="Note">a &#60;note&#62;</textarea>"#),
        "the note in its form, escaped: {lists}"
    );
    assert!(lists.contains("place not found"), "the lost one: {lists}");
    assert!(!lists.contains("note-item"), "{lists}");
    // The Quotes tab's export and copy texts, made in the module as on the instance:
    // no links, no bookmarks, `Note: ` and `***`.
    assert!(
        lists.contains(r#"data-file="A. Author — Book — quotes.md""#),
        "{lists}"
    );
    assert!(
        lists.contains("\n\nNote: a &#60;note&#62;\n\n***\n\ngone\n</textarea>"),
        "{lists}"
    );
    assert!(
        lists.contains("\n\nNote: a &#60;note&#62;\n\n— A. Author, Book\""),
        "{lists}"
    );
    // A note on a place (since 0.25): in the Bookmarks tab, labelled by its place,
    // with a note form (emptied, it is a bookmark again).
    let notes: Vec<shelfgauge_wasm::book::AnnotationRecord> =
        serde_json::from_value(serde_json::json!([
            { "id": "9b2c1f3a-0000-4000-8000-000000000001", "start_block": 3, "start_offset": 0,
              "end_block": 3, "end_offset": 0, "text": "", "prefix": "",
              "suffix": bookmark.suffix, "section_title": bookmark.section_title,
              "note": "a thought", "place_note": true, "created_at": 4 },
        ]))
        .unwrap();
    let with_note = book.lists(&notes).unwrap();
    let bookmarks_tab = with_note.find(r#"id="tab-bookmarks""#).unwrap();
    let quotes_tab = with_note.find(r#"id="tab-marks""#).unwrap();
    let item = with_note.find(r#"<li class="note-item""#).unwrap();
    assert!(bookmarks_tab < item && item < quotes_tab, "{with_note}");
    assert!(
        !with_note.contains("No bookmarks yet") && !with_note.contains("bookmark-item"),
        "not a bookmark, but the tab is not empty: {with_note}"
    );
    assert!(
        with_note.contains(r#"placeholder="Note">a thought</textarea>"#),
        "{with_note}"
    );
    assert!(
        with_note.contains(r#"class="mark-note-open" data-href="?part="#)
            && with_note.contains("&#38;from=mark#b3"),
        "the note leads to its place from the panel: {with_note}"
    );
    assert!(
        with_note.contains(r#"<span class="mark-note-text">a thought</span>"#),
        "{with_note}"
    );
    let find = book.find("маяк", Some(2)).unwrap();
    assert!(find.contains(r#"<div class="find-results""#), "{find}");
    assert!(find.contains(r#"class="current""#), "{find}");
    assert!(
        find.contains("?find=%D0%BC%D0%B0%D1%8F%D0%BA&#38;hit=1#b"),
        "{find}"
    );
    assert!(book.find("x", None).unwrap().contains("Type at least"));
    check_vector(
        "rendered.json",
        &serde_json::json!({
            "description": "the reader app's HTML of publication.json: parts[n] = part n, toc[n] = the contents at part n; quote of b2 6..20, bookmark and position at b3, lists of the records, find of the query (hit 2 followed)",
            "parts": parts,
            "toc": toc,
            "quote": serde_json::to_value(&quote).unwrap(),
            "bookmark": serde_json::to_value(&bookmark).unwrap(),
            "position": serde_json::to_value(&position).unwrap(),
            "records": [
                { "id": "0f8fad5b-d9cb-469f-a165-70867728950e", "start_block": 2, "start_offset": 6,
                  "end_block": 2, "end_offset": 20, "text": quote.text, "prefix": quote.prefix,
                  "suffix": quote.suffix, "section_title": quote.section_title, "note": "a <note>",
                  "created_at": 1 },
                { "id": "7c9e6679-7425-40de-944b-e07fc1f90ae7", "start_block": 3, "start_offset": 0,
                  "end_block": 3, "end_offset": 0, "text": "", "prefix": "",
                  "suffix": bookmark.suffix, "section_title": bookmark.section_title, "note": null,
                  "created_at": 2 },
                { "id": "a lost one", "start_block": 9999, "start_offset": 0,
                  "end_block": 9999, "end_offset": 0, "text": "gone", "prefix": "",
                  "suffix": "", "section_title": null, "note": null, "created_at": 3 },
            ],
            "lists": lists,
            "query": "маяк",
            "find": find,
        }),
    );
}

/// Times building, sealing and opening the publications of the books (any registered
/// format) in the directory named by `SHELFGAUGE_PUBLICATION_SAMPLES`, with the
/// default split, and reports blob sizes and the padding overhead:
/// `cargo test --release --test publication -- --ignored --nocapture`.
#[test]
#[ignore = "needs real books in SHELFGAUGE_PUBLICATION_SAMPLES"]
fn timing_on_real_books() {
    use std::time::Instant;

    let Ok(dir) = std::env::var("SHELFGAUGE_PUBLICATION_SAMPLES") else {
        eprintln!("SHELFGAUGE_PUBLICATION_SAMPLES is not set");
        return;
    };
    let registry = shelfgauge::format::Registry::with_builtin_formats();
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let config = ReaderConfig::default();
    println!(
        "| book | file | parts | images | build | seal | open + decode | render all | assemble + BookText | plaintext | deflate | sealed | padding |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    for path in paths {
        let Some(parser) = registry.for_path(&path) else {
            continue;
        };
        let data = std::fs::read(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        run_with_parser_stack(|| {
            let (Ok(metadata), Ok(content)) =
                (parser.parse_metadata(&data), parser.parse_content(&data))
            else {
                return;
            };
            let ms = |start: Instant| format!("{:.1} ms", start.elapsed().as_secs_f64() * 1e3);

            let start = Instant::now();
            let publication = build(
                &info(),
                &content,
                metadata.cover.as_ref(),
                &config,
                ImageMode::Original,
            )
            .unwrap();
            let built = ms(start);

            let key = BookKey::generate().unwrap();
            let start = Instant::now();
            let sealed = publication.seal(&id(), &key, &[]).unwrap();
            let seal_time = ms(start);

            let start = Instant::now();
            let manifest = Manifest::decode(
                &open(&id(), &key, BlobPath::Manifest, &sealed[0].1, LIMIT).unwrap(),
            )
            .unwrap();
            let blobs: Vec<PartBlob> = sealed[1..=manifest.parts.len()]
                .iter()
                .map(|(path, blob)| {
                    PartBlob::decode(&open(&id(), &key, *path, blob, LIMIT).unwrap()).unwrap()
                })
                .collect();
            for (path, blob) in &sealed[1 + manifest.parts.len()..] {
                open(&id(), &key, *path, blob, LIMIT).unwrap();
            }
            let opened = ms(start);

            let parts = manifest.split();
            let start = Instant::now();
            let html: usize = blobs
                .iter()
                .enumerate()
                .map(|(i, blob)| blob.render(&parts, i, &Links).len())
                .sum();
            let rendered = ms(start);
            assert!(html > 0);

            let start = Instant::now();
            let book = assemble(blobs, BTreeMap::new(), manifest.block_count).unwrap();
            let text = BookText::new(&book);
            let assembled = ms(start);
            assert!(!text.flat().is_empty());

            let plain: usize = publication.blobs().iter().map(|(_, b)| b.len()).sum();
            let compressed: usize = publication
                .blobs()
                .iter()
                .map(|(_, b)| compress(b).len())
                .sum();
            let padded: usize = sealed
                .iter()
                .map(|(_, b)| b.len() - HEADER_LEN - TAG_LEN)
                .sum();
            let total: usize = sealed.iter().map(|(_, b)| b.len()).sum();
            let kb = |n: usize| format!("{:.0} KB", n as f64 / 1024.0);
            println!(
                "| {name} | {} | {} | {} | {built} | {seal_time} | {opened} | {rendered} | {assembled} | {} | {} | {} | {:.1} % |",
                kb(data.len()),
                manifest.parts.len(),
                manifest.images.len(),
                kb(plain),
                kb(compressed),
                kb(total),
                (padded - compressed) as f64 * 100.0 / compressed as f64,
            );
            let largest = sealed.iter().map(|(_, b)| b.len()).max().unwrap();
            let smallest = sealed.iter().map(|(_, b)| b.len()).min().unwrap();
            println!(
                "|  | blobs {}: {}–{} |",
                sealed.len(),
                kb(smallest),
                kb(largest)
            );
        });
    }
}

#[test]
fn records_vector_is_stable() {
    // Sync records and device names under the account key (Phase 25), and the HMAC
    // record ids: what the reader app's WebCrypto code must reproduce. The plaintexts
    // are examples; the crypto does not depend on their shape.
    use shelfgauge::hub_client::keys::{
        self, AccountKey, encrypt_record, open_record, position_id, record_associated_data,
        shelf_id,
    };

    let key = AccountKey::new(std::array::from_fn(|i| 0x80 + i as u8));
    let content_key: Vec<u8> = (0..16).map(|i| 0x10 + i).collect();
    let examples = [
        (
            "annotation",
            "0f8fad5b-d9cb-469f-a165-70867728950e".to_owned(),
            r#"{"text":"Глава","note":null}"#,
        ),
        (
            "position",
            position_id(&key, &content_key),
            r#"{"block":12}"#,
        ),
        (
            "shelf_item",
            shelf_id(&key, &content_key),
            r#"{"title":"Книга"}"#,
        ),
        (keys::DEVICE_NAME_KIND, String::new(), "Home library"),
    ];
    let records: Vec<serde_json::Value> = examples
        .iter()
        .enumerate()
        .map(|(n, (kind, id, plain))| {
            let nonce: [u8; 12] = std::array::from_fn(|i| (0x30 + n * 16 + i) as u8);
            let sealed = encrypt_record(&key, kind, id, plain.as_bytes(), nonce);
            assert_eq!(
                open_record(&key, kind, id, &sealed).unwrap(),
                plain.as_bytes()
            );
            serde_json::json!({
                "kind": kind,
                "id": id,
                "nonce": hex(&nonce),
                "associated_data": hex(&record_associated_data(1, kind, id)),
                "plaintext_utf8": plain,
                "record": hex(&sealed),
            })
        })
        .collect();
    check_vector(
        "records.json",
        &serde_json::json!({
            "description": "AES-256-GCM records under the account key: record = version u16 BE || nonce || ciphertext || tag; associated data = 'sg-record' || version u16 BE || kind (UTF-8) || 0x00 || record id (UTF-8); device names use kind 'device' and an empty id. Record ids: position = base64url (no padding) of HMAC-SHA256(account key, 'position' || content key), shelf_item = the same with 'shelf'",
            "account_key": hex(key.as_bytes()),
            "record_version": 1,
            "content_key": hex(&content_key),
            "position_id": position_id(&key, &content_key),
            "shelf_id": shelf_id(&key, &content_key),
            "records": records,
        }),
    );
}

#[test]
fn personal_vector_is_stable() {
    // Personal records under a generation of the personal key, and the key slots of a
    // bundle and a pairing payload (V3 Phase 42): what the reader app's WebCrypto code
    // must reproduce.
    use shelfgauge_core::keys::{
        BUNDLE_KIND, KeySlots, PAIRING_KIND, Personal, encrypt_personal, open_personal,
        personal_associated_data, personal_id,
    };

    let personal: [u8; 32] = std::array::from_fn(|i| 0xa0 + i as u8);
    let examples = [
        Personal {
            kind: "annotation".into(),
            id: "0f8fad5b-d9cb-469f-a165-70867728950e".into(),
            plain: r#"{"text":"Глава","note":null}"#.as_bytes().to_vec(),
        },
        Personal {
            kind: "position".into(),
            id: "EBESExQVFhcYGRobHB0eHw".into(),
            plain: br#"{"block":12}"#.to_vec(),
        },
        // Larger than the first bucket: padded to the next one (288 bytes).
        Personal {
            kind: "annotation".into(),
            id: "7c9e6679-7425-40de-944b-e07fc1f90ae7".into(),
            plain: format!(r#"{{"note":"{}"}}"#, "Заметка ".repeat(15)).into_bytes(),
        },
    ];
    let records: Vec<serde_json::Value> = examples
        .iter()
        .enumerate()
        .map(|(n, record)| {
            let nonce: [u8; 12] = std::array::from_fn(|i| (0x50 + n * 16 + i) as u8);
            let (id, sealed) = encrypt_personal(&personal, 1, record, nonce);
            assert_eq!(&open_personal(&personal, &id, &sealed).unwrap(), record);
            assert_eq!(id, personal_id(&personal, &record.kind, &record.id));
            let padded = sealed.len() - 6 - 12 - 16;
            serde_json::json!({
                "inner_kind": record.kind,
                "inner_id": record.id,
                "plaintext_utf8": String::from_utf8(record.plain.clone()).unwrap(),
                "id": id,
                "key_id": 1,
                "nonce": hex(&nonce),
                "associated_data": hex(&personal_associated_data(&id, 1)),
                "padded_len": padded,
                "record": hex(&sealed),
            })
        })
        .collect();
    assert_eq!(records[2]["padded_len"], 288, "the second bucket");
    let account: [u8; 32] = std::array::from_fn(|i| 0x80 + i as u8);
    let mut slots = KeySlots::new(account);
    slots.add_personal(1, personal);
    slots.add_personal(2, [0x42; 32]);
    let wrapping: [u8; 32] = std::array::from_fn(|i| 0x60 + i as u8);
    let one_time: [u8; 32] = std::array::from_fn(|i| 0x20 + i as u8);
    let bundle = slots.seal(&wrapping, BUNDLE_KIND, [0x70; 12]);
    let pairing = slots.seal(&one_time, PAIRING_KIND, [0x71; 12]);
    assert_eq!(
        KeySlots::open(&wrapping, BUNDLE_KIND, &bundle).unwrap(),
        slots
    );
    check_vector(
        "personal.json",
        &serde_json::json!({
            "description": "Personal records: record = 2 u16 BE || key_id u32 BE || nonce || AES-256-GCM(personal key generation, padded(inner kind || 0x00 || inner id || 0x00 || JSON)) where padded = len u32 BE || data || zeros up to the publication buckets (256, then +1/8); associated data = 'sg-record' || 2 u16 BE || 'p' || 0x00 || id || 0x00 || key_id u32 BE; id = base64url (no padding) of HMAC-SHA256(personal key, 'p' || inner kind || 0x00 || inner id); the hub kind is 'p'. Key slots: 2 || count u8 || per slot (kind u8: 1 account, 2 personal; key_id u32 BE; key 32), sealed as a version 1 record of kind 'bundle' (under the wrapping key) or 'pairing' (under the link's one-time key) with an empty id",
            "personal_key": hex(&personal),
            "records": records,
            "account_key": hex(&account),
            "slots": hex(&slots.encode()),
            "wrapping_key": hex(&wrapping),
            "bundle": hex(&bundle),
            "one_time_key": hex(&one_time),
            "pairing": hex(&pairing),
        }),
    );
}

#[test]
fn recovery_vector_is_stable() {
    // The recovery code, its keys and the hub's copy of the key slots (V3 Phase 43):
    // what the reader app (WASM for the code and keys, WebCrypto for the copy) must
    // reproduce.
    use shelfgauge_core::keys::KeySlots;
    use shelfgauge_core::personal_export;
    use shelfgauge_core::recovery::RecoveryCode;

    let random: [u8; 17] = std::array::from_fn(|i| 0x31u8.wrapping_mul(i as u8 + 1));
    let code = RecoveryCode::from_random(random);
    let typed = code.grouped().to_lowercase().replace('0', "o");
    assert_eq!(RecoveryCode::parse(&typed).unwrap(), code);
    let keys = code.keys();
    let mut slots = KeySlots::new(std::array::from_fn(|i| 0x80 + i as u8));
    slots.add_personal(1, std::array::from_fn(|i| 0xa0 + i as u8));
    let sealed = keys.seal(&slots, [0x72; 12]);
    assert_eq!(keys.open(&sealed).unwrap(), slots);
    let export = personal_export::write(
        "olga.smiths@hub.example",
        1_800_000_000,
        vec![(
            "position".into(),
            serde_json::json!({"block": 40, "content_key": "AAECAwQFBgcICQoLDA0ODw", "updated_at": 1_800_000_004}),
        )],
    );
    check_vector(
        "recovery.json",
        &serde_json::json!({
            "description": "The recovery code: 26 characters of Crockford base32 (0-9 A-Z without I L O U) of the first 130 bits of 17 random bytes, shown in groups of 4 joined by '-'; parsing ignores case, spaces and dashes, reads O as 0 and I, L as 1. Its keys: PRK = HMAC-SHA256(32 zero bytes, the canonical code as ASCII); login key = HMAC-SHA256(PRK, 'shelfgauge recovery login key' || 0x01), wrapping key = HMAC-SHA256(PRK, 'shelfgauge recovery wrapping key' || 0x01); the hub keeps SHA-256 of the login key. The hub's copy: the key slots (see personal.json) sealed as a version 1 record of kind 'recovery' with an empty id under the wrapping key. The export: a JSON file of the personal records' plaintexts (format 'shelfgauge-personal-export', version 1)",
            "random": hex(&random),
            "code": code.as_str(),
            "grouped": code.grouped(),
            "typed": typed,
            "login_key": hex(&keys.login_key),
            "wrapping_key": hex(&keys.wrapping_key),
            "slots": hex(&slots.encode()),
            "nonce": hex(&[0x72; 12]),
            "sealed": hex(&sealed),
            "export": serde_json::from_str::<serde_json::Value>(&export).unwrap(),
        }),
    );
}

#[test]
fn record_plaintexts_are_stable() {
    // The JSON the reader app parses (Phase 26): fixed rows through the record
    // builders. A renamed or added field is a change of the sync protocol.
    use shelfgauge::annotations::store::UserData;
    use shelfgauge::hub::{AccountId, Secret};
    use shelfgauge::hub_client::keys::AccountKey;
    use shelfgauge::hub_client::store::{self, ShelfEntry, ShelfState};
    use shelfgauge::hub_client::{HubUrl, records};
    use shelfgauge::profiles::ProfileId;

    let userdata = UserData::open_in_memory().unwrap();
    let conn = userdata.lock();
    let owner = ProfileId::FIRST;
    let url = HubUrl::parse("https://hub.example.org").unwrap();
    let key = AccountKey::new([1; 32]);
    store::save_library(
        &conn,
        &url,
        AccountId::new([3; 16]),
        "home",
        &Secret::from_text("token"),
        &AccountKey::new([4; 32]),
        Some(&store::FirstAccount::test(
            owner,
            AccountId::new([2; 16]),
            key.clone(),
            "admin",
        )),
        0,
    )
    .unwrap();
    let content_key: Vec<u8> = (0..16).collect();
    let entry = ShelfEntry {
        content_key: content_key.clone(),
        publication: Some("00112233445566778899aabbccddeeff".parse().unwrap()),
        book_key: Some(BookKey::new([3; 32])),
        own: true,
        kind: store::ShelfKind::Upload,
        state: ShelfState::Uploading,
        instance: "Home library".into(),
        title: "Война и мир".into(),
        authors: "Лев Толстой".into(),
        published_at: Some(1_800_000_000),
        updated_at: 1_800_000_001,
    };
    store::begin_publish(&conn, owner, &entry).unwrap();
    store::set_state(&conn, owner, &content_key, ShelfState::Published, None).unwrap();
    conn.execute(
        "INSERT INTO annotations (id, profile_id, book_key, book_id, start_block, start_offset,
             end_block, end_offset, text, prefix, suffix, section_title, book_title,
             book_authors, note, created_at, updated_at)
         VALUES ('0f8fad5b-d9cb-469f-a165-70867728950e', 1, ?1, 7, 12, 3, 12, 9, 'quoted',
             'before ', ' after', 'Том 1', 'Война и мир', 'Лев Толстой', 'a note',
             1_800_000_002, 1_800_000_003)",
        [&content_key],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO reading_positions (profile_id, book_key, book_id, block, offset, suffix,
             progress, book_title, book_authors, updated_at)
         VALUES (1, ?1, 7, 40, 5, 'Глава', 379, 'Война и мир', 'Лев Толстой', 1_800_000_004)",
        [&content_key],
    )
    .unwrap();

    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    let shelf_item = text(
        records::shelf_item(&conn, owner, &content_key)
            .unwrap()
            .unwrap(),
    );
    let annotation = text(
        records::annotation(&conn, owner, "0f8fad5b-d9cb-469f-a165-70867728950e")
            .unwrap()
            .unwrap()
            .plain,
    );
    let position = text(
        records::position(&conn, owner, &content_key)
            .unwrap()
            .unwrap(),
    );
    check_vector(
        "record_plaintexts.json",
        &serde_json::json!({
            "description": "the JSON plaintexts of sync records (UTF-8, keys sorted); binary values base64url without padding, times Unix seconds, progress per mille",
            "shelf_item": shelf_item,
            "annotation": annotation,
            "position": position,
        }),
    );
}

#[test]
fn book_file_vector_opens() {
    // A whole book file (Phase 27) made from the sealed publication vector with fixed
    // nonces: the reader app's import checks open these exact bytes. Regenerate with
    // `SHELFGAUGE_WRITE_VECTORS=1` after a change of the container or `sg.json`.
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use shelfgauge::hub::AccountId;
    use shelfgauge::hub_client::book_file::{self, FileError, SgJson, SnapshotRecord};
    use shelfgauge::hub_client::keys::AccountKey;
    use shelfgauge::publication::format::container::{CONTAINER_VERSION, MIME};

    let publication: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(vectors_dir().join("publication.json")).unwrap(),
    )
    .unwrap();
    let id: PublicationId = publication["publication_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let book_key = unhex(publication["key"].as_str().unwrap());
    let blobs = publication["blobs"].as_object().unwrap();
    let mut sealed: Vec<(BlobPath, Vec<u8>)> = blobs
        .iter()
        .map(|(path, blob)| (path.parse().unwrap(), unhex(blob.as_str().unwrap())))
        .collect();
    let order = |p: &BlobPath| match p {
        BlobPath::Manifest => (0, 0),
        BlobPath::Part(n) => (1, *n),
        BlobPath::Image(n) => (2, *n),
    };
    sealed.sort_by_key(|(p, _)| order(p));

    // The account of the snapshot; the book key is in the manifest's header, under
    // generation 3 of the key of library `0f…0f` (see `publication.json`).
    let key = AccountKey::new(std::array::from_fn(|i| 0x80 + i as u8));
    let account = AccountId::new([0x24; 16]);
    let library = AccountId::new([0x0f; 16]);
    let library_key = AccountKey::new(
        unhex(publication["library_key"].as_str().unwrap())
            .try_into()
            .unwrap(),
    );
    let content_key = vec![7u8; 16];
    let item = serde_json::json!({
        "publication": id.to_string(),
        "book_key": URL_SAFE_NO_PAD.encode(&book_key),
        "content_key": URL_SAFE_NO_PAD.encode(&content_key),
        "kind": "file",
        "instance": "Home library",
        "title": "Book",
        "authors": "A. Author",
        "updated_at": 1_800_000_000,
        "format_version": FORMAT_VERSION,
    });
    // The owner's own shelf entry of a book file: a personal record.
    let personal: [u8; 32] = std::array::from_fn(|i| 0xa0 + i as u8);
    let (item_id, item_sealed) = shelfgauge_core::keys::encrypt_personal(
        &personal,
        1,
        &shelfgauge_core::keys::Personal {
            kind: "shelf_item".into(),
            id: shelfgauge::hub_client::keys::content_id(&content_key),
            plain: serde_json::to_vec(&item).unwrap(),
        },
        [0x61; 12],
    );
    let sg = SgJson {
        format: CONTAINER_VERSION,
        mime: MIME.to_owned(),
        format_version: FORMAT_VERSION,
        publication: id.to_string(),
        library: library.to_string(),
        key_scope: LIBRARY_SCOPE.to_owned(),
        key_id: 3,
        account: account.to_string(),
        snapshot: vec![SnapshotRecord {
            kind: "p".into(),
            id: item_id,
            data: URL_SAFE_NO_PAD.encode(item_sealed),
        }],
    };
    let file = book_file::write(&sg, &sealed);
    check_vector(
        "book_file.json",
        &serde_json::json!({
            "description": "a book file (.sgbook, container version 3) of publication.json: a stored zip of mimetype, sg.json and the sealed blobs; the book key is in the manifest's header under the library key (generation key_id); the snapshot holds the records as pushed: a delivery under the account key, personal records (kind p, see personal.json) under the personal key",
            "library_key": hex(library_key.as_bytes()),
            "library": library.to_string(),
            "key_id": 3,
            "account_key": hex(key.as_bytes()),
            "personal_key": hex(&personal),
            "account": account.to_string(),
            "content_key": hex(&content_key),
            "file": hex(&file),
        }),
    );
    let generations = [(3, library_key.clone())];
    // Another library, or a key generation this device does not have yet, decrypts
    // nothing.
    assert!(matches!(
        book_file::open(&file, &AccountId::new([1; 16]), &generations),
        Err(FileError::OtherLibrary)
    ));
    assert!(matches!(
        book_file::open(&file, &library, &[(2, library_key.clone())]),
        Err(FileError::UnknownKey(3))
    ));
    let opened = book_file::open(&file, &library, &generations).unwrap();
    assert_eq!(opened.id, id);
    assert_eq!(opened.book_key.as_bytes().as_slice(), book_key.as_slice());
    let manifest = Manifest::decode(
        &open(
            &id,
            &opened.book_key,
            BlobPath::Manifest,
            opened.blobs[0].1,
            LIMIT,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.title, "Book");
    assert_eq!(opened.blobs.len(), blobs.len());
}

#[test]
fn password_vector_is_stable() {
    // The keys of a hub password, as the reader app derives them in WASM and the
    // library on its computer (decomposed input: NFKC makes it "Café ﬁle" → "Café
    // file").
    use shelfgauge_core::password::{MIN_ITERATIONS, MIN_MEMORY_KIB, derive};
    let password = "Cafe\u{301} \u{fb01}le, пароль 7";
    let salt: [u8; 16] = std::array::from_fn(|i| 0x30 + i as u8);
    let keys = derive(password, &salt, MIN_MEMORY_KIB, MIN_ITERATIONS).unwrap();
    check_vector(
        "password.json",
        &serde_json::json!({
            "description": "hub password keys: NFKC, Argon2id (v0x13, p = 1, 32 bytes) with the salt, then HKDF-SHA256 with no salt and infos 'shelfgauge login key' / 'shelfgauge wrapping key' (one 32-byte block each)",
            "password": password,
            "salt": hex(&salt),
            "memory_kib": MIN_MEMORY_KIB,
            "iterations": MIN_ITERATIONS,
            "login_key": hex(&keys.login_key),
            "wrapping_key": hex(&keys.wrapping_key),
        }),
    );
}

/// The recompressions of [`image_size_report`]: the longest side of an image and the
/// JPEG quality.
const REPORT_VARIANTS: [(u32, u8); 2] = [(1600, 80), (1000, 75)];

/// What [`report_recompress`] did with an image.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum ImageClass {
    /// A GIF (may be animated): kept.
    Gif,
    /// Did not decode within the limits: kept.
    Undecodable,
    /// Uses transparency: resized PNG.
    Alpha,
    /// Not a JPEG, at most 256 colors (line art, diagrams): resized PNG.
    FewColors,
    /// Gray (all channels within a small tolerance): resized gray JPEG.
    Gray,
    /// Everything else: resized JPEG.
    Photo,
}

/// One image as [`image_size_report`] would publish it, at most `max_side` px on its
/// longest side and with JPEG quality `quality`: the bytes (the original when the
/// recompression saves less than 20 %), its class and whether it was replaced.
fn report_recompress(
    mime: &str,
    data: &[u8],
    max_side: u32,
    quality: u8,
) -> (Vec<u8>, ImageClass, bool) {
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
    use image::imageops::FilterType;

    if mime == "image/gif" {
        return (data.to_vec(), ImageClass::Gif, false);
    }
    let decoded = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|mut reader| {
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(16384);
            limits.max_image_height = Some(16384);
            limits.max_alloc = Some(512 * 1024 * 1024);
            reader.limits(limits);
            reader.decode().ok()
        });
    let Some(mut img) = decoded else {
        return (data.to_vec(), ImageClass::Undecodable, false);
    };
    if img.width().max(img.height()) > max_side {
        img = img.resize(max_side, max_side, FilterType::Lanczos3);
    }
    let rgba = img.to_rgba8();
    let alpha = rgba.pixels().any(|p| p[3] < 255);
    let gray = rgba.pixels().all(|p| {
        let [r, g, b, _] = p.0;
        r.abs_diff(g) <= 3 && g.abs_diff(b) <= 3 && r.abs_diff(b) <= 3
    });
    let few_colors = mime != "image/jpeg" && {
        let mut colors = std::collections::HashSet::new();
        rgba.pixels().all(|p| {
            colors.insert(p.0);
            colors.len() <= 256
        })
    };
    let class = if alpha {
        ImageClass::Alpha
    } else if few_colors {
        ImageClass::FewColors
    } else if gray {
        ImageClass::Gray
    } else {
        ImageClass::Photo
    };
    let mut out = Vec::new();
    let encoded = match class {
        ImageClass::Alpha | ImageClass::FewColors => img.write_with_encoder(
            PngEncoder::new_with_quality(&mut out, CompressionType::Best, PngFilter::Adaptive),
        ),
        ImageClass::Gray => {
            JpegEncoder::new_with_quality(&mut out, quality).encode_image(&img.to_luma8())
        }
        _ => JpegEncoder::new_with_quality(&mut out, quality).encode_image(&img.to_rgb8()),
    };
    if encoded.is_ok() && out.len() * 5 < data.len() * 4 {
        (out, class, true)
    } else {
        (data.to_vec(), class, false)
    }
}

/// Reports what would make the publications of the books (any registered format) in
/// the directory named by `SHELFGAUGE_PUBLICATION_SAMPLES` smaller, all sizes sealed
/// (compressed, padded, encrypted) as on the hub: the images' share, images no part
/// refers to (and that are not the cover), whether the cover is also an image of the
/// text, images with the same bytes as an earlier
/// one, and, for each of [`REPORT_VARIANTS`], dropping those and recompressing every
/// other image (resized, JPEG for JPEGs, PNG with transparency or at most 256 colors,
/// gray JPEG for gray images, GIFs kept, an image kept unless 20 % smaller); then the
/// classes of the images, their sizes in pixels, deflating images and deflate level 9 for the manifest and
/// parts. Decoding and encoding images unoptimized is slow, so:
/// `cargo test --test publication --config 'profile.dev.package."*".opt-level=3' -- --ignored --nocapture image_size_report`.
#[test]
#[ignore = "needs real books in SHELFGAUGE_PUBLICATION_SAMPLES"]
fn image_size_report() {
    use std::collections::BTreeSet;
    use std::io::Write as _;
    use std::time::Instant;

    let Ok(dir) = std::env::var("SHELFGAUGE_PUBLICATION_SAMPLES") else {
        eprintln!("SHELFGAUGE_PUBLICATION_SAMPLES is not set");
        return;
    };
    let registry = shelfgauge::format::Registry::with_builtin_formats();
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    let config = ReaderConfig::default();
    let key = BookKey::generate().unwrap();
    let kb = |n: usize| format!("{:.0} KB", n as f64 / 1024.0);
    let pct = |part: usize, whole: usize| {
        if whole == 0 {
            "–".to_owned()
        } else {
            format!("{:.0} %", part as f64 * 100.0 / whole as f64)
        }
    };
    let deflate9 = |data: &[u8]| {
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap().len()
    };

    let variants: Vec<String> = REPORT_VARIANTS
        .iter()
        .map(|(side, quality)| format!("{side} px q{quality}"))
        .collect();
    println!(
        "| book | file | sealed | images (sealed) | count | cover | unreferenced | duplicates | {} |",
        variants.join(" | ")
    );
    println!(
        "|---|---|---|---|---|---|---|{}",
        "---|".repeat(variants.len())
    );
    let mut classes: BTreeMap<(usize, ImageClass), (usize, usize, usize, usize)> = BTreeMap::new();
    let (mut file_total, mut sealed_total, mut images_total) = (0, 0, 0);
    let mut after_totals = vec![0usize; variants.len()];
    let mut dimensions: Vec<(ImageClass, u32, u32)> = Vec::new();
    let (mut text_default, mut text_best, mut img_raw, mut img_deflated) = (0, 0, 0, 0);
    for path in paths {
        let Some(parser) = registry.for_path(&path) else {
            continue;
        };
        let data = std::fs::read(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        run_with_parser_stack(|| {
            let (Ok(metadata), Ok(content)) =
                (parser.parse_metadata(&data), parser.parse_content(&data))
            else {
                return;
            };
            let Ok(publication) = build(
                &info(),
                &content,
                metadata.cover.as_ref(),
                &config,
                ImageMode::Original,
            ) else {
                return;
            };
            let sealed = publication.seal(&id(), &key, &[]).unwrap();
            let total: usize = sealed.iter().map(|(_, b)| b.len()).sum();
            let n_text = 1 + publication.parts.len();
            let images_sealed: usize = sealed[n_text..].iter().map(|(_, b)| b.len()).sum();
            for (_, plain) in publication.blobs().iter().take(n_text) {
                text_default += compress(plain).len();
                text_best += deflate9(plain);
            }
            for data in &publication.images {
                img_raw += data.len();
                img_deflated += compress(data).len();
            }

            // Images no part refers to and that are not the cover.
            let referenced = rendered_images(&content);
            let cover = publication.manifest.cover.map(|n| n as usize);
            let used = |n: usize| {
                Some(n) == cover || referenced.contains(&publication.manifest.images[n].id)
            };
            let unreferenced: Vec<usize> = (0..publication.images.len())
                .filter(|&n| !used(n))
                .collect();
            let unref_bytes: usize = unreferenced
                .iter()
                .map(|&n| sealed[n_text + n].1.len())
                .sum();

            // The cover: also an image of the text, or only the cover.
            let cover_cell = match cover {
                None => "none".to_owned(),
                Some(n) if referenced.contains(&publication.manifest.images[n].id) => {
                    format!("in the text ({})", kb(sealed[n_text + n].1.len()))
                }
                Some(n) => format!("only ({})", kb(sealed[n_text + n].1.len())),
            };

            // Used images with the same bytes as an earlier used one.
            let mut seen = BTreeSet::new();
            let duplicates: Vec<usize> = (0..publication.images.len())
                .filter(|&n| used(n) && !seen.insert(publication.images[n].as_slice()))
                .collect();
            let dup_bytes: usize = duplicates.iter().map(|&n| sealed[n_text + n].1.len()).sum();

            // Per variant: unreferenced dropped, duplicates once, the rest recompressed.
            let mut cells = Vec::new();
            for (v, &(side, quality)) in REPORT_VARIANTS.iter().enumerate() {
                let start = Instant::now();
                let mut smaller = publication.clone();
                let mut replaced = 0;
                for (n, data) in smaller.images.iter_mut().enumerate() {
                    if !used(n) || duplicates.contains(&n) {
                        data.clear();
                        continue;
                    }
                    let (out, class, done) = report_recompress(
                        &publication.manifest.images[n].mime,
                        data,
                        side,
                        quality,
                    );
                    if v == 0 {
                        let size = image::ImageReader::new(std::io::Cursor::new(&data[..]))
                            .with_guessed_format()
                            .ok()
                            .and_then(|reader| reader.into_dimensions().ok());
                        if let Some((width, height)) = size {
                            dimensions.push((class, width.max(height), width.min(height)));
                        }
                    }
                    let entry = classes.entry((v, class)).or_default();
                    entry.0 += 1;
                    entry.1 += data.len();
                    entry.2 += out.len();
                    entry.3 += usize::from(done);
                    replaced += usize::from(done);
                    *data = out;
                }
                let after: usize = smaller
                    .seal(&id(), &key, &[])
                    .unwrap()
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i < n_text || !smaller.images[i - n_text].is_empty())
                    .map(|(_, (_, b))| b.len())
                    .sum();
                after_totals[v] += after;
                cells.push(format!(
                    "{} (−{}, {replaced} replaced, {:.1} s)",
                    kb(after),
                    pct(total - after, total),
                    start.elapsed().as_secs_f64()
                ));
            }
            file_total += data.len();
            sealed_total += total;
            images_total += images_sealed;
            println!(
                "| {name} | {} | {} | {} ({}) | {} | {cover_cell} | {} ({}) | {} ({}) | {} |",
                kb(data.len()),
                kb(total),
                kb(images_sealed),
                pct(images_sealed, total),
                publication.images.len(),
                unreferenced.len(),
                kb(unref_bytes),
                duplicates.len(),
                kb(dup_bytes),
                cells.join(" | "),
            );
        });
    }
    let cells: Vec<String> = after_totals
        .iter()
        .map(|&after| {
            format!(
                "{} (−{})",
                kb(after),
                pct(sealed_total - after, sealed_total)
            )
        })
        .collect();
    println!(
        "| all | {} | {} | {} ({}) |  |  |  |  | {} |",
        kb(file_total),
        kb(sealed_total),
        kb(images_total),
        pct(images_total, sealed_total),
        cells.join(" | "),
    );
    println!();
    println!("| variant | class | images | original | recompressed | replaced |");
    println!("|---|---|---|---|---|---|");
    for ((v, class), (count, before, after, done)) in &classes {
        println!(
            "| {} | {class:?} | {count} | {} | {} ({}) | {done} |",
            variants[*v],
            kb(*before),
            kb(*after),
            pct(*after, *before),
        );
    }
    println!();
    let limits = [300, 600, 1000, 1600, 2400];
    println!(
        "| class | images | longest side {} > {} | median | max | median shorter side |",
        limits.map(|l| format!("≤ {l} |")).join(" "),
        limits[limits.len() - 1],
    );
    println!(
        "|---|---|{}---|---|---|---|",
        "---|".repeat(limits.len() + 1)
    );
    let mut by_class: BTreeMap<Option<ImageClass>, Vec<(u32, u32)>> = BTreeMap::new();
    for &(class, long, short) in &dimensions {
        by_class.entry(Some(class)).or_default().push((long, short));
        by_class.entry(None).or_default().push((long, short));
    }
    for (class, mut sizes) in by_class {
        let mut counts = vec![0; limits.len() + 1];
        for &(long, _) in &sizes {
            counts[limits
                .iter()
                .position(|&l| long <= l)
                .unwrap_or(limits.len())] += 1;
        }
        sizes.sort_unstable();
        let long_median = sizes[sizes.len() / 2].0;
        let max = sizes[sizes.len() - 1].0;
        let mut shorter: Vec<u32> = sizes.iter().map(|&(_, short)| short).collect();
        shorter.sort_unstable();
        println!(
            "| {} | {} | {} | {long_median} | {max} | {} |",
            class.map_or("all".to_owned(), |class| format!("{class:?}")),
            sizes.len(),
            counts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" | "),
            shorter[shorter.len() / 2],
        );
    }
    println!();
    println!(
        "Manifest and parts deflated: {} at the default level, {} at level 9 ({} of it).",
        kb(text_default),
        kb(text_best),
        pct(text_best, text_default),
    );
    println!(
        "Images: {} raw, {} deflated ({} of it).",
        kb(img_raw),
        kb(img_deflated),
        pct(img_deflated, img_raw),
    );
}

/// A book whose text shows a wide photo (3000×2000, JPEG: also the cover) and a small
/// PNG; the photo's bytes.
fn book_with_photo() -> (BookContent, Image) {
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(3000, 2000, |x, y| {
        image::Rgb([(x % 251) as u8, (y % 241) as u8, ((x * y) % 239) as u8])
    }))
    .write_to(
        &mut std::io::Cursor::new(&mut jpeg),
        image::ImageFormat::Jpeg,
    )
    .unwrap();
    let photo = Image {
        mime: "image/jpeg".into(),
        data: jpeg,
    };
    let small = Image {
        mime: "image/png".into(),
        data: common::PNG.to_vec(),
    };
    let image_ref = |id: &str| ImageRef {
        id: id.into(),
        ..ImageRef::default()
    };
    let main = Section {
        blocks: vec![
            Block::new(BlockKind::Paragraph(vec![Inline::Text("Before.".into())])),
            Block::new(BlockKind::Image(image_ref("photo"))),
            Block::new(BlockKind::Paragraph(vec![Inline::Image(image_ref(
                "small",
            ))])),
            Block::new(BlockKind::Paragraph(vec![Inline::Text("After.".into())])),
        ],
        ..Section::default()
    };
    let images: BTreeMap<String, Image> = [
        ("photo".to_owned(), photo.clone()),
        ("small".to_owned(), small),
    ]
    .into_iter()
    .collect();
    (BookContent::new(vec![Body::main(main)], images), photo)
}

/// Phase 31.7: `reduced` makes the wide photo 1080 px wide and smaller (the cover
/// found by its original bytes), keeps the small image's bytes; `original` keeps
/// every byte.
#[test]
fn reduced_images_are_smaller_and_original_ones_the_books_bytes() {
    let (content, photo) = book_with_photo();
    let config = ReaderConfig::default();
    let (manifest, _, images) =
        round_trip_with(&content, Some(&photo), &config, ImageMode::Reduced);
    let at = manifest.image_index("photo").unwrap() as usize;
    assert_eq!(manifest.images[at].mime, "image/jpeg");
    assert!(images[at].len() < photo.data.len());
    let decoded = image::load_from_memory(&images[at]).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (1080, 720));
    assert_eq!(manifest.cover, Some(at as u32), "still the cover");
    let small = manifest.image_index("small").unwrap() as usize;
    assert_eq!(images[small], common::PNG);
    let (manifest, _, images) =
        round_trip_with(&content, Some(&photo), &config, ImageMode::Original);
    let at = manifest.image_index("photo").unwrap() as usize;
    assert_eq!(images[at], photo.data);
}

/// Phase 31.7: `none` leaves the images out; the parts render as before, the images
/// without a source.
#[test]
fn without_images_the_text_still_renders() {
    let (content, photo) = book_with_photo();
    let config = ReaderConfig::default();
    let (manifest, parts, images) =
        round_trip_with(&content, Some(&photo), &config, ImageMode::None);
    assert!(manifest.images.is_empty());
    assert!(images.is_empty());
    assert_eq!(manifest.cover, None);
    let split = split(&content, &config);
    for (index, blob) in parts.iter().enumerate() {
        assert_eq!(
            blob.render(&manifest.split(), index, &Links),
            render_part(&content, &split, index, &Links)
        );
    }
}

/// Phase 31.7: image blobs are sealed in stored deflate blocks (no work on what does
/// not compress) and open as every blob does; parts are still compressed.
#[test]
fn image_blobs_are_stored_and_open_as_before() {
    use shelfgauge::publication::{compress, inflate, store};
    let (content, photo) = book_with_photo();
    let publication = build(
        &info(),
        &content,
        None,
        &ReaderConfig::default(),
        ImageMode::Original,
    )
    .unwrap();
    let key = BookKey::generate().unwrap();
    let sealed = publication.seal(&id(), &key, &[]).unwrap();
    let at = publication.manifest.image_index("photo").unwrap();
    let (path, blob) = sealed
        .iter()
        .find(|(path, _)| *path == BlobPath::Image(at))
        .unwrap();
    assert_eq!(open(&id(), &key, *path, blob, LIMIT).unwrap(), photo.data);
    assert!(blob.len() > photo.data.len(), "not deflated");
    let stored = store(&photo.data);
    assert!(stored.len() > photo.data.len());
    assert_eq!(inflate(&stored, LIMIT).unwrap(), photo.data);
    let text = b"words words words words words words words words".repeat(100);
    assert!(compress(&text).len() < text.len() / 10);
}

#[test]
fn registration_vector_is_stable() {
    // V3 Phase 44: the proof of work of a new library and the lookalike skeleton of
    // handles. A change here is a change of the registration protocol.
    use shelfgauge_core::address::handle_skeleton;
    use shelfgauge_core::pow;

    let challenge: Vec<u8> = (0u8..42).collect();
    let nonces = pow::solve(&challenge, 8).unwrap();
    assert!(pow::check(&challenge, &nonces, 8));
    let hashes: Vec<String> = (nonces.iter().enumerate())
        .map(|(i, n)| hex(&pow::puzzle_hash(&challenge, i as u8, *n)))
        .collect();
    let handles = ["smiths", "sm1ths", "the-smiths", "rnodern", "Olga_0"];
    let skeletons: serde_json::Map<String, serde_json::Value> = (handles.iter())
        .map(|h| ((*h).to_owned(), handle_skeleton(h).into()))
        .collect();
    check_vector(
        "registration.json",
        &serde_json::json!({
            "description": "The proof of work of a new library: 16 puzzles; puzzle i is solved by the first nonce n (from 0) for which SHA-256(challenge || i as one byte || n as 8 bytes little endian) starts with `bits` zero bits. The handle skeleton: lower case, '_' and '-' dropped, then 'rn' read as 'm', '0' as 'o', 'i' and '1' as 'l'.",
            "challenge": hex(&challenge),
            "bits": 8,
            "nonces": nonces.to_vec(),
            "hashes": hashes,
            "skeletons": skeletons,
        }),
    );
}
