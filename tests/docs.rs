//! Checks that the documentation stays in sync with the code: the User Guide
//! (`docs/book/`) and the README.

use std::path::{Path, PathBuf};

use shelfgauge::config::DEFAULT_CONFIG_TOML;

/// The User Guide's sources, or `None` in a packaged crate, which leaves them out.
fn book() -> Option<PathBuf> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/book/src");
    src.exists().then_some(src)
}

/// The Markdown files below `dir`, `SUMMARY.md` included.
fn chapters(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(chapters(&path));
        } else if path.extension().is_some_and(|e| e == "md") {
            found.push(path);
        }
    }
    found
}

/// `text` without its fenced code blocks.
fn prose(text: &str) -> String {
    let mut fenced = false;
    let mut out = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The targets of the Markdown links and pictures and of the `<img>` tags in `text`.
fn targets(text: &str) -> Vec<String> {
    let text = prose(text);
    let until = |rest: &str, end: char| rest.split(end).next().unwrap().to_owned();
    let links = text.split("](").skip(1).map(|rest| until(rest, ')'));
    let images = text.split("<img src=\"").skip(1);
    links.chain(images.map(|rest| until(rest, '"'))).collect()
}

/// The anchors mdBook gives the headings of `text`.
fn anchors(text: &str) -> Vec<String> {
    prose(text)
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            line.trim_start_matches('#')
                .trim()
                .to_lowercase()
                .chars()
                .filter_map(|c| match c {
                    ' ' => Some('-'),
                    c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

/// Every key of the default config file is described in the guide's appendix.
#[test]
fn the_guide_describes_every_config_key() {
    let Some(book) = book() else { return };
    let page = std::fs::read_to_string(book.join("reference/config.md")).unwrap();
    let config: toml::Table = DEFAULT_CONFIG_TOML.parse().unwrap();
    let mut keys = 0;
    for (section, table) in &config {
        for key in table
            .as_table()
            .expect("every top-level entry is a section")
            .keys()
        {
            let name = format!("| `{section}.{key}` |");
            assert!(page.contains(&name), "config.md does not describe {name}");
            keys += 1;
        }
    }
    assert!(keys >= 9, "only {keys} keys found");
}

/// Every chapter is in the table of contents (mdBook leaves out the others silently).
#[test]
fn every_chapter_is_in_the_summary() {
    let Some(book) = book() else { return };
    let listed = targets(&std::fs::read_to_string(book.join("SUMMARY.md")).unwrap());
    let files = chapters(&book);
    assert!(files.len() > 20, "only {} chapters found", files.len());
    for file in files {
        let name = file.strip_prefix(&book).unwrap().to_str().unwrap();
        let name = name.replace('\\', "/");
        assert!(
            name == "SUMMARY.md" || listed.contains(&name),
            "{name} is not in SUMMARY.md"
        );
    }
}

/// Every link between chapters, with its heading, and every picture leads somewhere.
#[test]
fn the_guides_links_and_pictures_exist() {
    let Some(book) = book() else { return };
    let mut checked = 0;
    for file in chapters(&book) {
        let text = std::fs::read_to_string(&file).unwrap();
        for target in targets(&text) {
            if target.contains("://") {
                continue;
            }
            let (path, anchor) = target.split_once('#').unwrap_or((&target, ""));
            let to = if path.is_empty() {
                file.clone()
            } else {
                file.parent().unwrap().join(path)
            };
            assert!(to.is_file(), "{}: no {target}", file.display());
            if !anchor.is_empty() {
                let there = anchors(&std::fs::read_to_string(&to).unwrap());
                assert!(
                    there.iter().any(|a| a == anchor),
                    "{}: no heading for {target}",
                    file.display()
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 50, "only {checked} links found");
}

/// The README is also shown on crates.io and shipped in the archives, where a relative
/// link leads nowhere; its files of this repository exist.
#[test]
fn the_readmes_links_are_absolute() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let targets = targets(include_str!("../README.md"));
    assert!(targets.len() > 5, "{targets:?}");
    for target in targets {
        assert!(target.starts_with("https://"), "a relative link: {target}");
        for prefix in [
            "https://raw.githubusercontent.com/holgertkey/shelfgauge/main/",
            "https://github.com/holgertkey/shelfgauge/blob/main/",
        ] {
            if let Some(path) = target.strip_prefix(prefix)
                && book().is_some()
            {
                assert!(root.join(path).is_file(), "no file for {target}");
            }
        }
    }
}

/// The project's page (`site/`, published with the guide by `scripts/build-site.sh`), or
/// `None` in a packaged crate, which leaves it out.
fn site() -> Option<PathBuf> {
    let site = Path::new(env!("CARGO_MANIFEST_DIR")).join("site");
    site.exists().then_some(site)
}

/// The site's HTML pages.
fn pages(site: &Path) -> Vec<(PathBuf, String)> {
    let mut found: Vec<_> = std::fs::read_dir(site)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "html"))
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect();
    found.sort();
    found
}

/// The values of the attribute `name` in `html`.
fn attributes(html: &str, name: &str) -> Vec<String> {
    let start = format!(" {name}=\"");
    html.split(start.as_str())
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_owned())
        .collect()
}

/// The source file in this repository of the site's path `path` (relative to the site's
/// root), as `scripts/build-site.sh` assembles it, or `None` for a guide's page that does
/// not exist.
fn site_source(path: &str) -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = if let Some(page) = path.strip_prefix("guide/") {
        let page = if page.is_empty() {
            "introduction.md".to_owned()
        } else {
            page.strip_suffix(".html")?.to_owned() + ".md"
        };
        root.join("docs/book/src").join(page)
    } else if let Some(picture) = path.strip_prefix("images/dark/") {
        root.join("site/images/dark").join(picture)
    } else if let Some(picture) = path.strip_prefix("images/") {
        root.join("docs/book/src/images").join(picture)
    } else if let Some(font) = path.strip_prefix("fonts/") {
        root.join("assets/fonts/inter").join(font)
    } else if path == "favicon.svg" {
        root.join("assets/icon.svg")
    } else if path.is_empty() || path == "./" {
        root.join("site/index.html")
    } else {
        root.join("site").join(path)
    };
    source.is_file().then_some(source)
}

/// Every link and picture of the project's page leads to a file of the assembled site,
/// to an element of the page, or to a file of this repository on GitHub.
#[test]
fn the_sites_links_and_pictures_exist() {
    let Some(site) = site() else { return };
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let css = std::fs::read_to_string(site.join("site.css")).unwrap();
    let mut checked = 0;
    for (file, html) in pages(&site) {
        let ids = attributes(&html, "id");
        let fonts = css
            .split("url(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap());
        let mut targets = attributes(&html, "href");
        targets.extend(attributes(&html, "src"));
        targets.extend(attributes(&html, "srcset"));
        targets.extend(fonts.map(str::to_owned));
        for target in targets {
            if let Some(path) =
                target.strip_prefix("https://github.com/holgertkey/shelfgauge/blob/main/")
            {
                assert!(root.join(path).is_file(), "{}: no {target}", file.display());
            } else if let Some(id) = target.strip_prefix('#') {
                assert!(
                    ids.iter().any(|i| i == id),
                    "{}: no {target}",
                    file.display()
                );
            } else if !target.contains("://") {
                let path = target.trim_start_matches('/');
                assert!(
                    site_source(path).is_some(),
                    "{}: no {target}",
                    file.display()
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 30, "only {checked} links found");
}

/// The page loads nothing from another host and runs no script, as its Content Security
/// Policy says; its pictures have a size and a text.
#[test]
fn the_site_loads_nothing_from_elsewhere() {
    let Some(site) = site() else { return };
    let css = std::fs::read_to_string(site.join("site.css")).unwrap();
    assert!(!css.contains("://"), "site.css names another host");
    assert!(!css.contains("@import"), "site.css imports a stylesheet");
    for (file, html) in pages(&site) {
        let name = file.display();
        assert!(
            html.contains(
                "content=\"default-src 'none'; style-src 'self'; img-src 'self'; font-src 'self';"
            ),
            "{name}: no strict Content-Security-Policy"
        );
        assert!(!html.contains("<script"), "{name}: a script");
        assert!(!html.contains("<iframe"), "{name}: an iframe");
        assert!(
            !html.contains(" style=\""),
            "{name}: an inline style, which the CSP blocks"
        );
        for src in attributes(&html, "src")
            .into_iter()
            .chain(attributes(&html, "srcset"))
        {
            assert!(!src.contains("://"), "{name}: {src} from another host");
        }
        for link in html.split("<link ").skip(1) {
            let link = link.split('>').next().unwrap();
            if !link.contains("rel=\"canonical\"") {
                assert!(
                    !link.contains("://"),
                    "{name}: <link {link}> from another host"
                );
            }
        }
        for img in html.split("<img ").skip(1) {
            let img = img.split('>').next().unwrap();
            for attribute in [" width=\"", " height=\"", " alt=\""] {
                assert!(
                    format!(" {img}").contains(attribute),
                    "{name}: <img {img}> without{attribute}"
                );
            }
        }
    }
}
