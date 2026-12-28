# Settings and config.toml

You can change almost everything in the browser, under **Settings** in the top bar (admins
only). The settings are kept in `.shelfgauge/config.toml`, which you can also edit by hand.

The file is made at the first start, with a comment on every setting. What is missing from
it has its default value. Unknown names are reported and ignored; a wrong value stops
shelfgauge with a message that names it. Saving in the browser keeps your comments.

## When a change takes effect

| Section | Changed in the browser on | Takes effect |
|---|---|---|
| `[server]` | **Settings → Server** | after a restart; **Save and restart** does it |
| `[scan]` | **Settings** | at the next scan |
| `[library]`, `[reader]`, `[annotations]` | **Settings** | at once |
| `[hub]` | **Settings → Hub** | at once |

A file edited by hand is read at the next start. **Settings → Server** and **Settings →
Hub** can be changed only at the computer with the library.

## `[server]`

| Setting | Default | Meaning |
|---|---|---|
| `server.bind` | `"127.0.0.1"` | The address to listen on. The default serves this computer only; `"0.0.0.0"` serves the network too and needs `auth = "password"`. |
| `server.port` | `8742` | The port. If it is taken, shelfgauge stops with an error and does not pick another, because the port is part of the address you bookmark. |
| `server.allowed_hosts` | `[]` | Other names and addresses this library is opened under, such as `["books.example.org"]`. A name without a port fits any port. |
| `server.base_path` | `"/"` | The path in front of every address behind another web server, such as `"/books"`. Only in the file. |
| `server.auth` | `"none"` | `"password"` lets people sign in from other devices with their profile's password. See [Reading over your own network](../family/remote.md). |
| `server.remote_admin` | `false` | Whether admins may change settings and profiles from other devices. |

## `[scan]`

| Setting | Default | Meaning |
|---|---|---|
| `scan.exclude` | `[]` | What not to read, as patterns like those of `.gitignore`: `["drafts/", "*.bak.epub"]`. |
| `scan.formats` | `["fb2", "epub", "txt"]` | The [formats](../start/formats.md) to look for; `"html"` can be added. Books of a format you take off leave the library at the next scan. |

## `[library]`

| Setting | Default | Meaning |
|---|---|---|
| `library.page_size` | `100` | How many entries a page of a list shows. |
| `library.reading_list_size` | `10` | How many books are under **Currently reading**; `0` hides the list. |

## `[reader]`

| Setting | Default | Meaning |
|---|---|---|
| `reader.split` | `"section"` | How a book is divided: `"section"` by chapters, `"size"` into parts of about the same length, `"none"` not at all. |
| `reader.section_depth` | `1` | With `"section"`: how deep to go. `1` divides at the top level only. |
| `reader.part_size` | `50000` | With `"size"`: the length of a part in characters. |
| `reader.max_part_size` | `300000` | No part is longer than this many characters, whatever `split` says; `0` means no limit. |
| `reader.remember_position` | `true` | Whether to remember where you stopped. |

Changing these does not move your notes or places.

## `[annotations]`

| Setting | Default | Meaning |
|---|---|---|
| `annotations.max_text_length` | `10000` | The longest quote, in characters: three or four book pages. |
| `annotations.max_note_length` | `10000` | The longest note, in characters. |
| `annotations.removed_book_retention_days` | `30` | How many days the notes of a removed book are kept in case it comes back; `0` deletes them at the next scan. |

## `[hub]`

| Setting | Default | Meaning |
|---|---|---|
| `hub.url` | `""` | The [hub](../family/hub.md)'s address, such as `"https://hub.shelfgauge.org"`; empty means no hub. It cannot be changed while the library is on it. |
| `hub.instance_name` | `""` | The library's name on phones; empty shows its handle. |
| `hub.sync_interval_minutes` | `5` | Minutes between syncs, from 1 to 1440. Changes are also sent soon after they are made. |
| `hub.show_online` | `true` | Whether members see that this computer is online, and when it usually is. |
| `hub.window_weeks` | `4` | How many past weeks that "usually" is worked out from (2 to 52). |
| `hub.window_share` | `50` | An hour counts as usual when the computer was online then in at least this percent of those weeks. |
| `hub.window_always` | `95` | From this percent of all hours, members see that it is online at any time. |
| `hub.images` | `"reduced"` | Pictures in books sent to phones: `"reduced"` to at most 1080 pixels wide, `"original"`, or `"none"`. |
