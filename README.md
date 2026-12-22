# shelfgauge

**A web library for your folder of ebooks.** Point shelfgauge at a folder with FB2, EPUB,
plain text or HTML books, loose or in `.zip` archives. It shows them by author, folder,
series and genre, and you read them in the browser. One program, nothing else to install.

**Website:** [shelfgauge.org](https://shelfgauge.org/)

**Current version:** 0.28.0

![A library in the browser](https://raw.githubusercontent.com/holgertkey/shelfgauge/main/docs/readme/library.png)

## What it does

- **Finds and sorts** your books, with covers, search, statistics and a list of duplicates.
  Your files are only read, never changed.
- **Reads well**: contents, footnotes, search in the book, focus mode, eight themes or
  your own colors, and your choice of font. It remembers your place.
- **Keeps your notes**: bookmarks, quotes and thoughts, also as Markdown files.
- **Is shared by a family**: each person has a profile with their own places and notes.
- **Goes with you**: read on a phone, offline too, and invite people who live elsewhere,
  through a *hub*, a server that keeps only encrypted copies.
- **Connects people**: letters between people of one hub, and libraries that open their
  catalogs to each other, if they want to.
- **Stays yours**: it runs on your computer and, without a hub, connects to nothing.

## Quick start

**1. Get it.** Download the program for Linux, Windows or macOS from the
[releases](https://github.com/holgertkey/shelfgauge/releases/latest), or build it with
[Rust](https://www.rust-lang.org/tools/install):

```sh
cargo install --locked shelfgauge
```

**2. Start it** with the folder your books are in:

```sh
shelfgauge ~/Books
```

**3. Open <http://127.0.0.1:8742/>** in a browser on the same computer. The books appear while
they are being found. Pick one in **Explore** and press **Read**.

`Ctrl+C` stops it. Everything shelfgauge stores is in `~/Books/.shelfgauge`.

### Try it on your phone

A hub carries your books to the phone. There is a public one to try, `hub.shelfgauge.org`:

1. In **Settings → Hub** enter `https://hub.shelfgauge.org` and save.
2. Choose a name for your library and for yourself, and press **Put the library on the hub**.
   Both are chosen for good.
3. Open a book, press **Read on phone** and scan the code with the phone.

> The public hub is for trying things out: room is limited, and it comes without any
> guarantee; its [terms](https://hub.shelfgauge.org/terms) say more. For every day, use a hub
> of someone you know or [run your own](https://github.com/holgertkey/shelfgauge/blob/main/docs/HUB.md).
> It is the same program.

<img src="https://raw.githubusercontent.com/holgertkey/shelfgauge/main/docs/readme/phones.png" alt="The bookshelf and a book open in the reader on a phone" width="480">

## Good to know

- shelfgauge is at an early stage (0.x): settings and addresses may still change.
- Your notes are in `.shelfgauge` and nowhere else, unless you use a hub. Back them up with
  `shelfgauge copy ~/Books`.
- PDF, MOBI and books protected by DRM cannot be read.
- By default only your own computer can open the library.

## Read on

- **[User Guide](https://shelfgauge.org/guide/)**: everything about reading, profiles,
  phones, mail, copies and settings
- [Running a hub](https://github.com/holgertkey/shelfgauge/blob/main/docs/HUB.md)
- [Changelog](https://github.com/holgertkey/shelfgauge/blob/main/CHANGELOG.md)
- [Architecture](https://github.com/holgertkey/shelfgauge/blob/main/docs/ARCHITECTURE.md), for
  developers
- [Problems and ideas](https://github.com/holgertkey/shelfgauge/issues)

## License

[MIT](https://github.com/holgertkey/shelfgauge/blob/main/LICENSE). The included fonts are under
the SIL Open Font License 1.1.
