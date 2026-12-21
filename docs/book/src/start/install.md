# Installation

shelfgauge is a single file. There is nothing to set up besides it: no database, no web
server.

## A ready program

Download the archive for your system from the
[releases page](https://github.com/holgertkey/shelfgauge/releases/latest) and unpack it:

| System | Archive ends in |
|---|---|
| Linux (x86-64) | `x86_64-unknown-linux-gnu.tar.gz` |
| older or unusual Linux (x86-64) | `x86_64-unknown-linux-musl.tar.gz` |
| Windows (x86-64) | `x86_64-pc-windows-msvc.zip` |
| macOS (Apple Silicon) | `aarch64-apple-darwin.tar.gz` |

Inside is the program, `shelfgauge` (`shelfgauge.exe` on Windows). Put it in a folder
your system looks for programs in, for example `~/.local/bin` on Linux, or run it by its
full path.

The programs are not signed with a developer certificate, so Windows and macOS may warn
at the first start. To check that a download is the released file, compare it with
`SHA256SUMS` from the same page:

```sh
sha256sum --ignore-missing -c SHA256SUMS
```

## With Cargo

If you have [Rust](https://www.rust-lang.org/tools/install), this builds and installs the
latest release:

```sh
cargo install --locked shelfgauge
```

`--locked` takes the versions of other packages that the release was tested with.

## From source

```sh
git clone https://github.com/holgertkey/shelfgauge
cd shelfgauge
cargo build --release
```

The program is then `target/release/shelfgauge`.

## Check it

```sh
shelfgauge --version
```

## Updating

Stop shelfgauge, replace the file (or run the `cargo install` command again) and start it.
The library's data is brought up to date at the first start. It cannot go back to an
older version afterwards, so [make a copy](../safety/copies.md) first if you may want to.

If your library is on a hub, the hub must be updated before the library. The library says
so when the hub is too old for it.

## Removing it

Delete the program. To remove what it stored about a library, delete the `.shelfgauge`
folder inside the folder with the books. That also deletes your notes and reading places;
the books stay.
