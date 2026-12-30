# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Build numbers (`+NNN`) do not get their own sections.

## [Unreleased]

## [0.29.0] - 2026-12-30

Libraries of other hubs: people find a library by its full address, ask it for its
catalog and books and write letters to it and its people, each through their own hub.
Several accounts in one browser, everything of your own in My profile, and more of what
the hub allows shown on the Dashboard. Update the hub first, then the libraries. The
hub's database migrates itself at the first start and does not go back: `update.sh`
keeps a copy. A `hub.toml` of an older version stays valid; a hub with one name in
`allowed_hosts` exchanges with other hubs from the first start on, unless `[network]`
says `exchange = "off"` (docs/HUB.md). Phones get the new reader from the hub.

### Added

- **Dashboard → Hub** shows where the library stands on its hub (used, new, established),
  how many days it still counts as new, and its limits now and afterwards. A new library
  is also told so where a limit is met: on the Dashboard, at **Who may ask for the
  catalog** and where people are invited.
- **About this hub** on **Dashboard → Hub**: who runs the hub, its terms and version, how
  long it keeps things, and what each person and other libraries may do there.
- **This hub's rules** in the form that puts the library on a hub: what a library may
  store and do there, at first and later.
- **Next steps** at the end of Explore, for admins: put the library on a hub, pair your
  phone, set your hub password, make your recovery code and the library's, each with a mark
  once it is done. The list folds and stays folded in this browser.
- **People** in Mail: a button on the **Direct** tab lists everyone you have had letters or
  a group with, by name, also when the letters are deleted. Pressing someone opens your
  letters with them or starts one. Select several people and press the pen to start a group
  with them.
- In a book in the hub reader an envelope at the left edge of the status line, shown with
  the page numbers, means unread letters. Pressing it opens Mail.
- **Several accounts in one browser** of the hub reader, of different libraries or of the
  same one. The button with your initials, now also in Mail, opens My
  account; pressed there, it opens a menu with your other accounts to switch to, **Add
  account**, **Sign out** and **Sign out of all accounts**. A dot on the button means unread
  letters of another account on this device. Marks made as one account are sent also
  after you switch to another. A link to a book of another account, or its book file, asks
  first: **Switch and open**. Other open tabs say that you switched and keep what you began
  there in the account it belongs to.

- Hub: exchange with other hubs. Hubs know each other by name and by a signing key, and a
  signed-in device can look up a library of another hub by its address. The new section `[network]` in `hub.toml` says with which hubs (`open` by
  default, `listed` or `off`), this hub's name and the day's limits;
  `shelfgauge hub peers` lists the other hubs and allows or denies one, and `hub status`
  warns when a hub's key changed.
- Hub: a request to a library of another hub, for its catalog or for a book, and the
  library's answers go through both hubs. Each hub vouches for its own people.
- **Readers from other libraries** takes requests from people of other hubs, with their full
  address, and **Trust a library by its address** takes a library of another hub.
  **Automatic** stays for people of your own hub. While another hub does not answer, only its
  people wait.
- Letters between hubs: to people and libraries of another hub, a library's replies and its
  automatic letters. A person takes them only from people they wrote to or allowed, and from
  a library they wrote to or asked for access. Group conversations stay on one hub.
- **Libraries of other hubs in the hub reader.** **Find a library** takes a full address such
  as `smiths@hub.example.org`. You can ask that library for its catalog, browse it in Explore
  and ask for its books, as with a library of your own hub. The catalog and the books come
  from the other hub directly: it sees your IP address and when you read, and the reader says
  so before you ask.
- **Letters to other hubs in Mail:** write to `olga.smiths@hub.example.org` or to a library
  there. **Mail settings** can allow and block people of other hubs. When the other hub does
  not answer, the letter waits with **Send again**.

### Changed

- A library may have up to 64 profiles (before 16), and a group in Mail up to 64 people
  (before 20), where the hub's operator allows it: `max_members` stays 16 and
  `group_members` 20 by default.
- Inviting more people to a group than the hub takes letters for in a day no longer ends
  in a list of failures: Mail says how many are invited and when to send the rest, with
  **Invite the rest**.
- Hub: `lending.max_record_bytes` must be at least 3072. A smaller value refused requests
  or answers between libraries.
- A new library opens on **Explore**, until there is something on your Bookshelf.
- The hints for a hub's address, in **Settings → Hub**, the command line help, `config.toml`
  and the guide, all name the public hub, `https://hub.shelfgauge.org`.
- After the library is put on a hub, the page says to set a hub password and make a recovery
  code: no password is asked before.
- **My profile** has everything of your own in one place: you, the appearance, **Sign-in**
  and your devices. Sign-in lists the PIN, the **library password** and the **hub password**
  with its recovery code one under another, and says where each is asked. One that cannot be
  set now stays there and says why: a PIN, for example, needs a second profile. The hub
  password and the recovery code moved there from Phone and devices.
- **Profiles** is about the other people: your own row is marked **You** and leads to My
  profile. The buttons name what they change: **Remove library password**, **Reset hub
  password**.
- One account at a time in the hub reader: the Bookshelf, Explore, Mail and My account show
  the active account only. **All shelves** and the list of libraries above the Bookshelf
  are gone; the menu in My account takes their place.
- After signing in, the hub reader opens the Bookshelf at once; its books come while it is
  open. Before, the form said **Working…** until everything had come.
- The library's page for other devices says **Sign in** instead of **Log in**, as the hub
  reader does.
- **Delete** for the selected conversations in Mail is in the **⋯** menu, beside **Block**.
- Explore in the hub reader: the marks **on your shelf**, **asked** and **refused** have
  an icon each and stand at the right edge of the book's last line; the book card shows
  the same mark beside its buttons.
- The other labels (**error** and **DRM** in the library's lists, **place not found**,
  **This device**, and **invitation** and **keys changed** in Mail) look the same: a thin
  gray frame and a colored icon. In the library's lists they stand at the right edge too.
- The book card in Explore names the library the book is from, with its address and a
  link to its catalog.
- A page in focus mode has more room for the text: it starts closer to the running head
  and goes down to the status line. Their fades show only while the text is scrolled.
- The line over the lists in Mail works as the one in a book's sidebar: **‹** and **›**
  page through every tab, the selected rows are lit, and the buttons say how many are
  selected. Groups can be selected too, to mark them read: the button is an open
  envelope, on only while something unread is selected. On a phone a tap at the left
  edge of a row selects it.
- Letters in Mail are oldest first now, with the newest at the end, next to the reply
  line; **Aa** still offers newest first. In a long conversation a round arrow shows
  while you scroll and goes straight to the first or the last letter.
- Bookmarks are named by their place and chapter, **37% · Chapter I** instead of
  **Bookmark 2 · 37%**, and listed in the order of the book, like quotes. Deleting one no
  longer renames the others. The Markdown files name them by chapter too.
- On the Bookshelf of the hub reader **from** and the library's name are gray with a pale
  line under them, so the book's title stands out. In letters the writer's name is gray
  like the time beside it, and in color only while the letter is unread.
- Quotes on a phone are made by whole words. A long press selects as the browser does,
  and the bar at the bottom has one button, **Quote**: with it the browser's menu and
  handles go, and a tap on the last word completes the quote. More taps move its ends, a
  swipe goes on to the next page; then **Save**, **Note** or **✕**. Without it a tap
  beside the selection clears it, as elsewhere in the browser.
- The members of a group in Mail are in the sidebar instead of above the letters.
  **5 people ›** under the group's name opens them, as does the new button on the
  **Groups** tab. Pressing a person opens your letters with them or starts one. Whoever started the
  group can remove several people at once; **Rename** and **Leave** are in the **⋯** menu.

### Fixed

- An invite into the library was valid for 7 days even where the hub's
  `member_invite_max_days` allows longer.
- On a hub that takes only short letters (`max_letter_bytes`), a letter or a reply that is
  too long is refused before it is sent, not after.
- People already in a group could miss the letters of someone newly invited when the
  invitations used up the starter's letters of the day.
- One hub that does not answer no longer holds up the library's sync once per account.
- After **Change library keys**, requests still waiting on a hub that keeps them longer
  than 30 days could become unreadable when the hub was unreachable for a moment: the
  library deleted the old keys too early. It keeps them now until the hub says how long.
- A request for another library's catalog could say **Not sent yet: this device was
  offline** although it was sent.
- With two accounts of one library in a browser, a book opened as the older one, so the
  place and the bookmarks could go to the wrong account. It opens as the active one.
- Signing out of one account deleted the downloaded books that another account in the
  same browser also has.
- **Sign out of all accounts** (before **Sign out of all**) lost marks that could not be
  sent without saying so. It names the
  accounts and asks once more now.
- In the hub reader installed on a phone the bars above and below the page stayed white
  under every theme. The status bar has the theme's background now, and the navigation
  bar is always dark, so it is never bright under a dark theme. An app installed before
  gets the dark bar when Chrome next updates it, or at once when installed again.
- A book the hub's operator had taken down could stay open in the hub reader until the
  page was loaded again, when the hub answered while the book was still being opened.
- After a page turn in focus mode, the lowest parts of the letters of the line before the
  page (as in **p** and **y**) showed under the running head, most of all with Merriweather.
- A book another library shared said **from** the person's own library on the Bookshelf,
  and its link led to the own library's catalog or nowhere. It names the library that
  shared it now and opens the book's card in that library's catalog.
- The rows selected in Mail stay selected when the lists are drawn again, for example
  after a conversation is opened.
- Someone invited to a group in Mail and removed before joining was not told: the
  invitation stayed, and after **Join** their letters reached no one. They see now that
  they were removed.
- The genres on a book card stood far apart on a touch screen when they took more than
  one line.
- The text of the main buttons (**Open** and others) was white on the light accent of the
  dark themes and hard to read; it is black there now.
- A footnote in an EPUB whose notes are in documents outside the reading order, each note
  under a heading with its number (as in many books converted from FB2), showed every
  note of that document instead of its own. Such a document is now one note per heading.
  The library reads its books again once after the update; bookmarks and quotes stay in
  place. A book already on a phone keeps the old notes until it is sent to the hub again.
- After the screen went off or the browser was minimized, a phone that had dropped the
  page showed the book at the place where it had been opened, and a few seconds later
  that place replaced the reading position. The book is at the line you left now.
- In focus mode the top bar could appear by itself, for example at the end of a chapter
  when the phone went offline or online. Only your own scroll up shows it now.

### Security

- Dependencies with published advisories are updated: `serde_json`, `tokio`, `rustix`,
  `zip`, `ctutils`.

## [0.28.0] - 2026-12-21

Letters between the people of one hub, books shared between libraries, and a library
without an owner: a copy of the whole library, a recovery code of its own, and the
Dashboard. A 0.28.0 hub keeps working with libraries of 0.26.0 and 0.27.0, which do not
take part in what is new; update the hub first, then the libraries. The hub's database
migrates itself at the first start and does not go back: `update.sh` keeps a copy. A
`hub.toml` of an older version stays valid and keeps its numbers. Hub operators with
the systemd units of `deploy/hub/` install the new ones for the higher limit of open
files (docs/HUB.md, Updates). Phones get the new reader from the hub.

### Added

- **Dashboard.** Admins get a third tab beside Bookshelf and Explore, with what needs
  attention (requests for the catalog, letters without a reply, notices of the hub's
  operator, books that could not be read, identical copies), the state of the library,
  its hub, its people and the other libraries, maintenance, and the last entries of the
  admin log. The number on the tab counts the requests and the conversations that wait
  for an answer. A library that is online learns within half a minute that the hub's
  operator suspended it, ended that or left a notice (needs a hub of this version).
- **Trusted libraries.** On Dashboard → Readers from other libraries, **Trust their
  library** beside a request or a person with access, or the library's address typed
  there before anyone asked (needs a hub of this version), lets the people of that library in
  without an admin from then on: to the catalog, or to the catalog and books. They still
  ask for themselves, only so many people of one library get in this way, and someone whose
  access was removed, or whose request was declined or blocked, waits for an admin.
  Someone with the catalog only gets books after **Allow books**. The page shows who gave
  each access. The admin log lists these changes.
- **The catalog for anyone who asks.** **Who may ask for the catalog** on Settings → Hub
  has a third choice, **Automatic**: anyone on the hub who asks gets the catalog without
  an admin, but books only after **Allow books**. The default stays **Closed**. How many
  people get in without an admin, of each trusted library (50) and of everyone else
  (200), is set there too; further requests wait.
- **A copy of the library.** **Make a copy of the library** on Settings → Server and
  `shelfgauge copy [PATH] [--to FILE]` make one `.zip` of the library's `.shelfgauge`
  folder: profiles, notes, reading places, settings and the hub's data, without the
  caches that rebuild themselves. The databases go in whole while the library runs. By
  default the copy is put beside the library's folder as
  `shelfgauge-<folder>-<date>.zip`. To restore, unpack it into the folder with the
  books. `shelfgauge copy --check FILE` lists what a copy holds. The copy holds the
  library's hub token and keys, and the personal keys of the people who made the
  library's computer their device. It is not encrypted, so keep it as safe as the
  library.
- **This computer is my device.** On My profile → Phone and devices, anyone with an
  account on the library's hub can **Sign in on this computer** with their hub
  password, or with a link from **Add a device** in the hub reader. The library's
  computer then becomes one of their devices, and their marks and reading positions
  made there reach their phone. The page warns that whoever administers the computer
  can read the notes made there. **This computer is no longer my device** takes their
  personal key off the computer again. While the computer is their device, the same
  page pairs their phone, lists and removes their devices, changes their hub password,
  and makes their own recovery code. Putting the library on a hub asks the
  admin who does it whether the computer is their device (ticked by default); left
  unticked, nobody gets an account until they are invited.
- **The admin log.** The Dashboard lists, for a year, what admins did that
  touches everyone: role changes, deleted profiles, the library's recovery code and
  restores, and who made the library's computer their device or stopped. `shelfgauge
  profiles log` prints the same. `shelfgauge profiles set-role NAME admin|reader`
  changes a role from the command line.
- **The library's recovery code.** A library on a hub can make a recovery code of its
  own on Settings → Hub (shown once, with a text file to download; **New library
  recovery code** replaces it). If the library's computer or folder is lost without a
  copy, the code restores the library on its hub into a fresh library on another
  computer (Settings → Hub → **Restore a library from its recovery code**): its
  members, their accounts, its keys, its handle and what it sent to the hub, as they
  were, with a new token. The hub hands it out only after a delay (`[libraries]
  recovery_delay_hours`, 72 by default) during which the library, if it still runs,
  shows the restore on every admin page and can cancel it. The code is apart from
  anyone's personal recovery code and gives no one's notes: after a restore each
  person who wants the new computer as their device signs in on it again. The library's
  sealed vault on the hub follows its changes by itself (`[libraries]
  max_vault_bytes`). The page also advises a copy of the library's folder. The same
  from the command line: `shelfgauge recovery code`, `status` and `cancel`, and
  `shelfgauge recovery restore HUB HANDLE PATH` (run it again after the delay).
- Libraries can share books with people of other libraries they gave access to their
  catalog. It is off twice by default: the hub's operator turns it on with
  `[lending] outsiders = true` in `hub.toml` (with `book_requests_per_day`,
  `book_request_days`, `max_lent_copy_days` and `book_reads_per_minute`), and a
  library's admin with **Share books with people who have access** in Settings →
  Hub, with the books per person and day and the days a copy
  stays on the hub. A person with access asks with **Ask for this book** on a book's
  card in the other library's catalog; the library answers while its computer is on,
  with a copy kept on the hub for a few days that only the people it gave access can
  read, or with why it cannot share. The book goes on the person's Bookshelf and stays
  readable on their devices; it makes no book file. Dashboard → Readers lists the
  copies on the hub; Dashboard → Hub and `shelfgauge hub status` count them and their
  reads. The hub's terms of use get a section on sharing while it is on.
- People of one hub can write letters to each other. The hub reader gets a **Mail**
  tab with the number of unread letters, and Mail is laid out like the book reader:
  the conversations in the sidebar, the open one as a column of letters in a font,
  size and width of its own (`Aa`, also oldest or newest first; the theme is shared
  with the books), focus mode (`f`), search in your letters on the device (`/`), and
  a star (in a letter's ⋯ menu, with
  Delete) that keeps a letter on the **Saved** tab on all your devices. **New letter**
  (the pen, `w`) to a person's address (`name.library`) or a library's; a **reply**
  line at the bottom of an open conversation (`r`), so it stays in view, also above
  a phone's keyboard; a reply from a letter's ⋯ menu (one's own letters too) quotes
  the words you selected in it, or its start, with a link back to it (the library
  sees the quote too); Send again for a letter the hub did not
  take; and for several conversations at once Mark read, Delete and Block. Letters are
  sealed on the device to the other person's key, made from their personal key: the
  hub sees who writes to whom and when, never what is written. The
  reader remembers each person's key and holds their letters with a warning when it
  changes, until you choose Continue. Everyone takes letters from their own library; in
  **My account → Mail settings** you can also take them from the people you write to
  and the ones you allow by address, and block anyone. Export and Import carry letters,
  contacts and stars.
- People can write to a library that takes requests from other libraries (*On
  request*). Its admin reads the letters in **Dashboard → Letters** and replies there,
  signed with the library's name and optionally their own; the admin never writes
  first, and replies only for a while after the person's last letter.
  The page is laid out as Mail in the hub reader: the conversations in a list (waiting
  for a reply, all, automatic letters only) with a search, the open one beside it, and
  the reply under it, which may quote a letter. **No reply needed** takes a conversation
  off the list of those waiting until the person writes again. All admins share the
  mailbox, with what is read and marked.
- **Automatic letters.** A library on a hub writes a short letter when something
  happens to a person of another library: their request arrived, access was granted or
  declined, a book was sent or cannot be shared. **Settings → Automatic letters** holds
  the texts, each with a switch, placeholders such as `{name}` and `{book}`, and
  **Restore default**; Access removed is off until you switch it on. **Tell us more** on a
  request asks the person who they are while the request waits. **Break** and
  **Closing** write to everyone with access, after a confirmation. The hub reader marks
  these letters *automatic letter* and shows the library's answer below them. The
  answer itself arrives also with a letter switched off. An invite or password reset
  page now offers a text to send with the link. Needs a hub of this version.
- **Group conversations.** A letter to several people of the hub, their addresses
  separated by commas in **New letter**, starts a group; the letter's first line is
  its name. Each person gets an invitation with **Join** (with a reply if you like)
  and **Decline**, and groups have a **Groups** tab of their own with their unread
  letters. The group's members are listed above its letters, with who joined, who is
  still invited and who left; the one who started it can **Invite**, **Remove** and
  **Rename**, and anyone can **Leave**. A letter that starts with the address of
  someone not in the group asks the starter whether to invite them. Each letter is
  sealed for every member separately, and the hub keeps no group, no list and no
  name. A letter that did not reach someone says so, with **Send again**. Groups go
  with Export and Import.
- Hub operators get a `[mail]` section in `hub.toml`: the largest letter, letters per
  day per person and per library, new correspondents per day, the share of a library's
  quota left for books, how long a library may reply, and the most allowed and blocked
  people. `shelfgauge hub status` and `hub library <n>` count the day's letters,
  library replies and automatic letters, and the refusals by a limit include book
  requests and group letters. `hub mail pause` stops every letter too, also within one
  library. A library's admin sees its replies and automatic letters of the day in
  Dashboard → Hub.
- Hub operators can set `group_members` (20, the most people of a group) and
  `groups_per_account` (50, the groups one person can be in) in `[mail]`.
- A hub sheds load when its server is too slow: once requests wait for the database
  longer than `[limits] shed_wait_ms` (500 ms), devices' and other libraries'
  readers' reads are answered "busy" for a moment, which the reader and the library
  treat as the hub being briefly out of reach. Writes, syncs, held calls and a
  library's own requests always go on. `shelfgauge hub status` shows the wait for the
  database and warns about any shed.

### Changed

- **A User Guide.** The documentation is now a book, <https://holgertkey.github.io/shelfgauge/>,
  written anew: reading, profiles, phones, mail, other libraries, copies, commands and
  settings. The README is short, with a quick start.
- **The lists of the Bookshelf fold.** Currently reading, On the shelf and Family is
  reading, here and in the hub reader: they are open until you fold one, the device
  remembers it, and the folded line says how many books there are.
- **Headings that stand out.** The sections of the settings pages, My profile and the
  Dashboard begin with a band in the theme's color. On Settings → Hub they are folded,
  and each line says how things stand (whether there is a recovery code, who may ask for
  the catalog, whether books are shared). On Settings they are folded too; a section with
  a value not saved yet says **changed**, and the links to the other settings pages are at
  the top. On My profile the password, the PIN, the reading settings and the other
  browsers fold the same way, and so does **My account** in the hub reader, where a
  notice leads straight to its section.
- **Addresses on a hub are permanent.** A person's name in their library
  (`olga.smiths`) is chosen for good: **Change name** and **Change your address** are
  gone. How a person appears to the library can still be changed at any time. A
  library's handle can be corrected only until the library is first used (someone signs
  in on a device, or a book is sent to the hub). The pages where a name or a handle is
  chosen say so.
- **The address of someone deleted is not given to anyone else soon.** The name of a
  deleted person, and the handle of a deleted library that was used, are held for 180
  days (`[libraries] name_reuse_days` in `hub.toml`; 0 = never given again). An
  established library's handle is held as before (`handle_reuse_days`), an unused one's
  is free at once. Looking up a held address says that it is no longer here, and
  Settings → Hub lists the names held in the library and until when.
- When an address you know belongs to someone else now, the hub reader says so before it
  sends anything there, also for the addresses of a new group and **Allow letters
  from**.
- **A library has no owner any more.** Profiles are readers or admins, and the first
  profile is an admin like any other: another admin may change its role or delete
  it, as long as one admin stays. Nobody's personal key is kept on the library's
  computer unless that person chose it as their device. Every profile's annotation
  export goes into its own folder under `annotations/profiles/`, the first profile's
  too (its files are moved there once). After the upgrade, the library's computer
  becomes a device of the former owner's account by itself at its first sync, and
  the hub keeps that account as an ordinary one. Nothing changes for that person.
- A device of an account without a hub password (one only ever paired, such as the
  first admin's phone) removes the account's other devices without a password.
- A library whose `[hub] url` is empty makes no call to a hub, even if it was put on a
  hub before. The hub stays optional: everything a library does on its own works
  without one, and a test keeps it so.
- A hub serves many more libraries on the same server. Reads are answered beside
  writes (`[server] db_readers` read-only connections), a library's usage is kept as
  counters instead of summed at every write, the times someone was last seen are
  written once a minute, and a check with nothing new no longer reads the database.
  A push or an account page of a library with many books costs up to 20 times less,
  and 1 000 busy libraries no longer see answers taking seconds.
- A hub fits its limits to the server: `max_held_calls`, `max_total_bytes` and
  `db_readers` are `"auto"` in a new `hub.toml`, worked out from the CPUs, memory,
  free disk and open files at the start and at `hub reload`. A number still wins;
  `shelfgauge hub limits`, `hub status` and `hub check` show each value with where it
  came from.
- A hub answers a catalog that has not changed with `304 Not Modified`, so a reader
  opening Explore again downloads nothing, and covers may be kept for a day.
- A hub also speaks HTTP/2 to its proxy (h2c on the same port).
- A library checks the hub less often while nothing happens: about 4 requests a
  minute instead of 7.
- The hub reader sends the reading position when you stop reading (when the page is
  hidden or you leave the book), instead of 10 seconds after every page turn.
- A field that takes only a library's handle or a person's name also takes it with a
  leading `@`, as the short form shows it (`@mylib` for `mylib`): putting a library on
  a hub, changing its handle, restoring it from its recovery code (on Settings → Hub
  and `shelfgauge recovery restore`), and choosing one's address in an invitation. Full addresses already took it.
- The library's reader opens another part of a book in the same page, without loading
  the page again, as the hub reader does. Without scripts it works as before.
- The library's pages are divided as the hub reader's are, with or without a hub.
  **Bookshelf**, the first page, has what you read: Currently reading, the new **On the
  shelf** (the books sent to your phone) and Family is reading. **Explore** has what the
  library has: the books added last and the figures. The sidebar
  with the authors and folders is the same on both.
- What is not a setting moved from Settings to the new **Dashboard**: **Readers from
  other libraries** (the old address leads to the new one), Rescan, **Re-read all
  books**, **Clear the content cache** and **Export annotations**, and from Settings →
  Hub the usage, the day's counts and the operator's notices. What needs attention is
  shown there instead of on Explore; those without the Dashboard still see it on
  Explore. **Clear "Currently reading"** is only on the Bookshelf (**Clear list**).
- On the Bookshelf of a library on a hub, a book under Currently reading that is not on
  your phone says **Only on this computer**, and an admin can send it from there with
  **Read on phone**; your place and notes go with it.
- The folder checkbox **Show in Explore** is now **Show to members**, beside **Show to
  other libraries**. The folders shown stay as they were.
- **Switch profile** (on another device **Sign out**) is the last entry of the avatar
  menu, also for admins.
- Settings → Profiles has two parts: **On this computer**, the profiles that open the
  library itself, and **Through the hub**, the people who read only on their own phone
  or computer. Each has its own form to add someone, folded until it is needed. People
  of the second part have no role to change. Someone invited who has not joined yet
  gets **New invite link**. Settings and the Dashboard count the two apart.

### Fixed

- Restoring a library from its recovery code on a hub without a delay could say that it
  had to wait, when this computer's clock was behind the hub's. The hub decides now.
- The page with an invite link said that the library's admin could read the person's notes.
  That has not been so since 0.26.0: the admin can reset the password and end the access to
  the books, but cannot read notes and letters.
- When the hub had no room for another reader of the library (`[lending] max_grants`),
  an allowed request stopped the sync there, so that access removed to make room was not
  removed either. The request now goes back to the admin and the rest is carried out.
- A hub raises its limit of open files at start (often 1 024, which a few hundred
  online readers could reach) and warns when it is still too low for
  `max_held_calls`; the systemd units in `deploy/hub/` set `LimitNOFILE=65536`.
- A hub with more than about 4 000 devices active within a minute spent a fifth of
  its CPU on its request limits, and every sync made SQLite parse its query again.
- A hub no longer gives a deleted library's, account's or device's number to a new
  one. A library created right after the newest one was deleted took over its
  numbers, and with them its limits of the day (its owner could be refused looking up
  libraries) and its counters in `hub libraries` and `hub status`; the operator log
  could name the wrong library.
- The hub reader opened a book at its saved place and then saved the place one block
  earlier (the block was scrolled to again after the place was put back, which moved
  its line under the top bar). Each opening moved the reading position back a little,
  and the moved place, pushed later, could replace a newer place read on another
  device.
- A device back from offline no longer replaces a newer note, bookmark or reading place
  on the hub with its older one. The hub refuses a change made from an older version
  than it holds; the device or library then takes the newer one, merges it and sends
  its own only if that is newer. Before, the newer version could be lost with the device
  it was made on. Devices and libraries of 0.27 still send their changes the old way;
  when one replaces a newer version, the device or library that holds it sends it again
  at its next sync. Before, that device kept it to itself, and the others kept the
  older one.
- A note changed on a device while its book was taken off the shelf elsewhere is no
  longer dropped there before it was sent.
- The hub reader puts the page back at the place left on Forward too, not only on
  Back, and at the right line in a part with images.
- On a computer that is one of your devices, reading on in a book of your hub shelf did
  not save the place while the place before it was still waiting to be sent to the hub
  (with the hub out of reach, until it was back). A newer note or place from another
  device could also stop the sync while a change of the same one waited here.
- A reading position that could not be saved is tried again at the next stop.

## [0.27.0] - 2026-12-05

Asking other libraries by their address, on one hub: people find a library, ask for
its catalog and read it once the library allows. A 0.27.0 hub keeps working with
libraries of 0.26.0, which simply do not take part; update the hub first, then the
libraries. Phones get the new reader from the hub.

### Added

- `shelfgauge-core` gets public-key cryptography for asking other libraries and for
  mail (module `crypto`): sealing to a public key and letters between two keys with
  HPKE (RFC 9180, X25519 and AES-256-GCM), and Ed25519 signatures, checked against the
  standards' test vectors. Nothing uses it yet.
- Libraries get public keys and a card: a library on a hub makes its key pairs and
  publishes them with a signed card (name, description, languages), edited in
  Settings → Hub, where **Change library keys** gives it new keys signed by the old
  ones. Signed-in devices can look a library up by its address on the same hub
  (`POST /api/lookup`); an unknown address is answered as such, and each account has
  a small daily budget of unknown answers. Hub operators get a `[lookup]` section in
  `hub.toml` and `shelfgauge hub library <n> reset-keys` for a library that lost its
  keys.
- The hub reader gets **Find a library** and links `/to#<address>`: a library's card
  with its address next to its name. The reader remembers the library's keys in your
  personal data and warns when they change without the library's signature.
- Hubs and libraries get the groundwork for asking other libraries: a mailbox per
  library on the hub, where a signed-in device leaves a request sealed to the
  library's key and stamped by the hub with its account, opened by the library on its
  computer; reply tokens for the library's answers, read tokens and blocks. Hub
  operators get a `[lending]` section in `hub.toml` with the mailbox's limits.
- People can ask another library for its catalog: on a library's page in the hub
  reader (**Find a library**), **Ask for the catalog** sends a request with a name and
  an optional message, sealed to the library's key. A library chooses in Settings →
  Hub whether it takes requests (closed by default); its admin allows, declines or
  blocks each one on the new page **Settings → Readers from other libraries**, and
  can remove access later. The answer comes back to the person's devices sealed: the
  person's own library learns nothing of it, and the hub cannot read it (it can tell
  only from how long the library keeps the request's reply token). The reader shows the
  request's state, with Cancel, Leave and Ask again, and lists other libraries in My
  account. Hub operators get `grant_reply_days` in `[lending]`.
- People with access read the other library's catalog: **Open its catalog** opens it
  in Explore, with a switch between your own library and the others, search, and
  what is new since your last visit on this device. A library chooses which folders
  other libraries see with a second checkbox next to each folder; that catalog has
  no links to the library's own books and is sealed under a key only the people with
  access hold. **Change audience key** on Settings → Readers from other libraries
  gives them a new one. Asking another library for a book comes later. Hub operators
  get `reads_per_minute` in `[lending]`.
- Hub operators see the traffic between libraries: `shelfgauge hub status` shows the
  day's access requests, answers and catalog reads, the mailboxes and the people
  granted access; `hub libraries` and `hub library <n>` show each library's counts of
  the day and its refusals by a limit (counts per library only, never per person, and
  only for the current day). `shelfgauge hub mail pause --for <time>` stops all
  requests and answers between libraries for a while, `hub mail resume` lifts it. A
  `[watch] mailbox_percent` setting warns about a filling mailbox. A library's admin
  sees in Settings → Hub what the library itself received and sent today, never
  what its people asked other libraries.

## [0.26.0] - 2026-12-01

The first release of the network of libraries. Libraries and hubs of 0.25.0 and
0.26.0 do not work with each other: update the hub first (it starts with an empty data
directory), then the libraries, which register on it and invite their members again.
Phones get the new reader from the hub.

### Added

- Hub operators get their first tools on the server: `shelfgauge hub status`
  (`--json` for scripts) tells whether the hub serves, its libraries and accounts,
  storage, held calls, requests refused by a limit and what needs attention;
  `hub limits` lists every setting in force and where it comes from; `hub library <n>`
  shows one library; `hub log` prints the operator's own append-only log.
- `shelfgauge hub reload` (or `systemctl reload shelfgauge-hub`) applies an edited
  `hub.toml` without a restart; `shelfgauge hub check` without a URL checks the file
  first.
- A library or one person can be suspended (`hub library <n> suspend`,
  `hub account <name.library> suspend`): read only, with signing in, reading and
  exporting kept; the library's admin sees every action of the operator with its
  reason on **Settings → Hub**, next to the library's quotas in use, and
  the members see a suspension on **My account**.
- `shelfgauge hub notice "<text>"` tells every library and reader something; a new
  `[operator] terms_version` makes the reader say once that the terms changed.
- New `hub.toml` settings: `[libraries] max_members`, `[limits] max_held_calls` and
  `max_held_calls_per_token`, and `[watch]` thresholds and `status_file`, which
  `shelfgauge-hub-watch` now checks.
- The hub's reader puts the books of your shelf on the device before you open them,
  so a book sent by your library reads on a train or a flight. **My account → On this
  device → Download books ahead**: all on the shelf (the default), only the books you
  are reading, or off. Up to 1 GB in all; a book over 50 MB downloads when you open
  it; nothing with Data Saver on. The reading fonts come along.
- A small cloud beside the page numbers in the reader's status line (shown with the
  top bar) says that marks and places are saved on the device and wait for the
  internet; the progress line keeps the whole width.
- Offline, a book not on the device yet says it comes by itself, or offers
  **Download when online**; Explore says from which day its catalog is.
- **Page turn** in the reader's settings on a touch screen: Shutter (the default),
  Fade (the text fades out and back in, a little to the side of the turn) or Off,
  which turns pages at once. Kept with the other reading settings.
- Scrolling through a book (a finger, the wheel, Space or Page Down, the arrows)
  down lights up your reading place for a moment, as a page turn lights its kept
  line: the line you go on reading from, after the last line you saw at the bottom
  (that line itself when a picture or a table follows it, at the end of a chapter or
  after a very short scroll). Not for a scroll up, back to what you read, nor for a
  jump.
- **Line highlight** in the reader's settings: how long that line stays lit after a
  page turn or a scroll, 1 s (the default), 2 s or 4 s, or Off. With Off the line
  kept on the last page of a chapter is still lit until you touch the screen. Kept
  with the other reading settings.
- Your notes, quotes, bookmarks, reading places, finished marks and the books you
  opened from a link or a book file are sealed under a personal key that only your
  devices hold: the library's admin can reset your password and manage your access to
  the books, but cannot read them. The key is made on your first device when you
  accept an invite, and comes with signing in on another one; the library keeps an
  opaque copy of them, which `shelfgauge profiles restore-backup <name>` puts back if
  the hub loses them. For the library's own account nothing changes: its computer is
  one of its devices.
- **My account → Add a device**: after your password, a QR code and a link that add a
  new phone or tablet to your account in 10 minutes, once, with your notes and without
  typing the password there; for the library's own account on its phone too, without
  the library's computer. At the device limit the new device lists the devices to
  remove.
- **My account → Your devices** looks like the lists of quotes in the reader: a box on
  each device and a line of actions over them, **Rename** for this device (its name is
  sealed, the hub never sees it) and **Remove** for several devices with one password;
  this device first, the dates in one form on every device.
- **A recovery code**: your first device shows it once, with **Copy** and
  **Download**; **My account → New recovery code** makes another (the old one stops
  working). With it, **Sign in → Forgot your password → Use your recovery code** sets
  a new password and gives you your notes back, even with every device lost.
  **Trust the code to the library** (off by default) lets the library's **Reset
  password** link bring your notes back too; the reader says plainly that the admin
  can then read them.
- After a **Reset password** link, a device you were signed in on before asks you to
  **Set a new password on this device**: your notes are sealed only under a password
  you set yourself, never under the link's, which the admin may know. Your devices
  stay signed in through a reset.
- A device without your notes' key offers **Start my notes anew**; notes made under an
  older key stay on the hub until a device that holds them comes back (**Keep older
  notes**, which moves them to the current key) or you choose **Forget old data**.
- **My account → Export personal data** saves your notes, quotes, bookmarks, places
  and books from files as one file; **Import** adds such a file to an account, in
  this library or another. **Leave the library** reminds you to export first.
- New `hub.toml` settings `[libraries] deletion_delay_days` (14) and
  `expiry_warning_days` (30).
- With open registration a new library pays with a few seconds of work on its
  computer (a proof of work, `[libraries] registration_pow`), and a flood of new
  libraries makes the work harder and then pauses registration
  (`new_libraries_per_hour`); the library waits it out by itself, up to an hour.
  **Put the library on the hub** answers at once and the page shows how it goes.
- A new library is on probation for 14 days (`probation_days`): at most 256 MiB, 6
  accounts and 3 invites of new members a day (10 a day after it). Settings → Hub
  says until when.
- A library nobody uses (no sign-in on a device, no book sent to a phone) is deleted
  from the hub after 7 days (`unused_library_days`), and its handle is free again;
  Settings → Hub tells the date before, and why after.
- A library holds its handle once it is in use, out of probation and was online on
  30 days (`established_active_days`): **Change handle** stops, and when the library
  is deleted its handle is never given out again (`handle_reuse_days`). A change of
  the handle before that starts the count of days online again.
- A handle that looks like a taken one (`sm1ths` for `smiths`, `rn` for `m`, `0` for
  `o`, dashes and underscores dropped) is refused.
- `[libraries] registration = "closed"`: no new libraries, not even with an invite
  code.
- Operator commands: `shelfgauge hub registration open|invite|closed`,
  `hub registration pause --for 2h` and `resume`, `hub deny add|remove <network>`,
  `hub probation <n> end|extend --days N`,
  `hub library <n> establish|unestablish`; `hub status`, `hub libraries` and
  `hub library` show the registrations of the last hour and day, probation, the held
  handles and the network a library registered from (kept during its probation only).
- While the library's computer is off, Explore and a book waiting for its copy say
  when it is usually online, in your local time ("usually online 19:00–23:00",
  tomorrow, on a weekday, or at any time). The library works it out from the hours
  it was online in the last 4 weeks (`[hub] window_weeks`, `window_share`,
  `window_always`), after a week, and sends it sealed in its catalog: only its own
  members see it, and not when `[hub] show_online` is off.
- A request for a book shows when the library got it ("… got the request"), before
  the book comes or a refusal says why.

### Changed

- A library back after some time offline first sends the books its members asked
  for meanwhile, then updates its catalog, which then names them; the admin's
  **Sync** does the same.
- Settings in order: everything about the library on its hub is on one page,
  **Settings → Hub**, in the order it is needed and each at the same place before and
  after: the hub's address, putting the library on the hub (then its state there and
  the handle), the settings on the devices, the library key, deleting it on the hub.
  Each person's own phone, devices, address and hub password are on **My profile →
  Phone and devices**. **Settings → Server** keeps the server's settings, and the
  profiles with their invites, roles, PINs and passwords have their own page,
  **Settings → Profiles** (`/settings/profiles`, also in the avatar menu); Settings
  keeps a line with the count and the way there. The old address `/profile/hub` leads
  to Phone and devices.
- A new hub address is used as soon as it is saved, without a restart; the server's
  settings are applied with one button, **Save and restart**, which says so before.
- The avatar menu in the top bar is there with one profile too, the way to **My
  profile** (and Phone and devices); Switch profile only with several profiles. My
  profile's **Devices** section, the other browsers signed in to the profile, is
  called **Other browsers**.
- A library admin's **Delete** of a member's profile keeps their account on the hub
  for 14 days (`deletion_delay_days`), read only: the person sees the date on every
  device and can sign in and export meanwhile. The profile stays in **Settings →
  Profiles** with the date and **Cancel deletion**, and goes when the hub deletes the
  account; a member being deleted gets no new library key. **Leave library** is still
  at once.
- **Settings → Profiles** shows when a member's account expires (with
  `expiry_days` set on the hub), from 30 days ahead, unless a device of theirs is used.
- Turning a page back returns to exactly the page you turned from, with the line at
  its bottom covered as before; several turns back retrace the turns forward. Without
  a turn to retrace (after a scroll or a jump), the page before is the one a turn
  forward would come from, so turning forward again comes back to the same page. A
  turn back lights no line.
- **Back to text** after a link in a book takes the whole status line, with a **×**
  at its end, instead of squeezing the progress line: the × means you stay where
  the link led, the reading place is saved from there again and the progress line
  comes back. Above the text, the way back has its × as well.
- With the Auto theme, a second tap on **Auto** in the reader's settings shows the
  other side's theme for now (the night's by day, the day's at night), on this device
  only; it follows the system again when the system switches, after 12 hours, or on a
  third tap. **Custom** moved under **Auto**, first in the row of dark themes.
- The font in the reader's settings is chosen from a menu instead of eight buttons,
  which shortens the panel on a phone; the menu shows the chosen font's name in that
  font, and opening the panel no longer downloads every reading font.
- A page turn on a touch screen looks like a shutter: the page you leave slides off,
  to the left forward and to the right back, uncovering the next one; the running
  head and the status line stay. A swipe holds the page under your finger: let it go
  past a third of the screen, or throw it, and the page turns; else it comes back.
  Quick taps still turn at once. Nothing moves with reduced motion; a browser without
  view transitions keeps the short slide.
- On the last page of a part the line to read on from, somewhere down the page,
  stays lit until you touch the screen, scroll or press a key, instead of 3.6 s; a
  turned phone puts it out. In the library and the hub reader.
- `hub.toml` is strict: an unknown key, or caps that contradict each other, keep the
  hub from starting (or a reload from applying) and say which key; a hub serving a
  data directory refuses a second one on it.
- `hub takedown`, `hub delete-library` and a `hub quota` change need `--reason`, which
  the library's admin is told; `delete-library` deletes only a suspended library
  unless `--now`.
- Addresses on the hub take the form of the network of libraries, like an e-mail
  address: `grandma.smiths@hub.example.org` (the person, their library, the hub), shown
  in full wherever it is your own or meant to be passed on; on its own hub, short, as a
  handle: `@grandma.smiths`, a library `@smiths`. Names and handles no longer take a
  dot. Sign in with the full address or `grandma.smiths`; the old form
  `grandma@smiths` is refused.
- A hub starts with an empty data directory: it refuses the database of a hub of 0.25
  or older (move it aside first). Libraries forget their old hub at the update
  (books, profiles, marks and the folders shown in Explore stay), register again and
  invite their members again.
- Invites ask less: **Invite someone** takes a name only if you want one (without it
  the profile is called after the day until the person joins), and the person's invite
  page asks only their address and a password. How they appear in the library, a name
  in any script and a colour, is set in **My account → How you appear** on any of
  their devices; **Change your name** there is now **Change your address**.
- `GET /api/info` names the hub's `protocol`; a library refuses a hub of another
  protocol (an older hub, or one that left this library's behind) with a plain
  message, and the hub reader asks to be reloaded.
- The hub's reader goes to another part of the book without loading the page again:
  the next part, a page turn at a part's edge, the contents, a note, a search result
  or the track show the part at once, twice as fast for a long part, without
  "Opening the book…" and the same without the internet. Back returns from a jump
  (the contents, a note, a search result) and leaves the book after reading through
  its parts.
- What you mark in a member's profile on the library's computer stays on that
  computer; the member's marks from their devices no longer appear there.
- A book a member opened by a link no longer tells the library: after its copy on the
  hub expired, asking for it sends it again only from Explore.
- Book files are made in a new format (their marks sealed as above); files from
  0.25 and older say they were made by an older shelfgauge.
- A password reset through the admin keeps your notes on the devices you are signed
  in on; a device signed in with the reset password reads the books but makes no
  marks for now.
- A book on the device opens at once, also when the hub is slow to answer: it no
  longer waits up to 4 s for the hub, nor up to 3 s for a position read on another
  device. That position, when newer, comes a moment later: the page goes there by
  itself if you have not started reading yet, else it offers **Continue where you read
  on another device**.

### Fixed

- A member who just joined no longer waits minutes for their first book request:
  the library reads its member list as soon as the hub names someone it does not
  know yet, instead of at its next full round (every `sync_interval_minutes`).
- A pairing, invite or book pairing link opened on a device that still kept an older
  version of the hub's reader first updates the reader, then uses the link (an older
  reader could pair an unnamed device and then ask to sign in).
- A library without a name for the devices (an empty **The library's name on the
  devices**) no longer sends its folder's name: the devices show its short address,
  `@mylib`, also on My account; taking the name away reaches the devices already set
  up.
- The Bookshelf's "from …" shows the library's current name (or `@handle`) on every
  book, also those that came before a rename.
- **Settings → Hub** names the library by its short address with `@`.
- The library knows its own book files put back on the shelf by its id on the hub,
  not by its name: a rename no longer makes them look like another library's. The
  library folder's name is no longer used for anything: putting the library on a hub
  suggests its short address from the library's name, else the field starts empty.
- In focus mode the first line of a page is no longer shaded at the top (its
  capitals and accents were) by the fade under the running head: the page starts
  where the letters clear it. In the library and the hub reader.
- The library's name now reaches every device of its members, also a phone paired
  with Read on phone or signed in on a new device (before, only an invite brought it,
  and the reader showed the handle); a new name in Settings → Hub reaches
  them too. Without a name yet, the reader shows the library's short address
  (`@smiths`).
- A book asked for again while the library was already sending it (two of its tasks
  taking the same request) was answered with a refusal, so the phone stopped waiting
  half a second before the book came; such a request now waits for that upload.
- In the hub's reader, **Back to text** from a note in another part returns at once:
  the browser shows the page left again as it was, instead of opening the book anew
  (which took seconds, and sometimes did not end without the internet). Another part
  of a book already open in the tab no longer waits for the hub before it opens.

### Removed

- `shelfgauge hub migrate` and everything for hubs, libraries and readers of
  0.18–0.20 (the last pull of their accounts, the old browser state).

## [0.25.0] - 2026-11-18

### Added

- Six reading fonts come with shelfgauge, for the book text: Literata, PT Serif,
  Merriweather, Lora, Inter and JetBrains Mono (SIL Open Font License 1.1, in
  `assets/fonts/`), next to the system Sans and Serif. The reading settings show each
  font's name in that font, in two columns. A font is downloaded only when it is used;
  the hub reader keeps it on the device for reading offline.
- Two light themes with a tint: Mist (light gray) and Sage (light green); and two
  dark themes like Navy: Forest (dark green) and Wine (dark red). Four light and four
  dark themes: the theme circles in the reading settings show Auto and the light ones
  in the first row, the dark ones and Custom in the second. The theme menu goes in the
  same order: Auto, Light, Sepia, Mist, Sage, Dark, Navy, Forest, Wine, Custom (`t`
  cycles in this order).
- Custom theme: choose a background and an accent, and the rest of the theme (text,
  panels, borders, the selection, the profile colors) is made from them. It always
  stays readable: a color with too little contrast keeps its hue and is made lighter or
  darker, and the reading settings say so. Choosing Custom the first time starts from
  the theme shown, so nothing changes until you pick a color. Set in the reading
  settings (the pickers apply while you move them) or on My profile.
- Auto with a day and a night theme of your choice: Auto follows the device's light or
  dark setting, and now shows, say, Sepia by day and Navy at night instead of always
  Light and Dark (Custom can be either, by its background). It switches at once when a
  phone goes into night mode while a book is open. Set in the reading settings while
  Auto is chosen, or on My profile.
- Keep screen on: while you read, the screen of a phone or tablet does not go dark;
  10 minutes after the last page turn (5 or 30 in the reading settings, or Off) the
  device's own screen timeout applies again. In both readers, the library's and the
  hub's; it needs HTTPS (or `localhost`), so a library opened over plain HTTP shows
  the setting disabled.
- In the hub reader, `from <library>` under a book on the Bookshelf links to the
  book's card in Explore when the book is in the catalog this device keeps; the card
  goes back to the Bookshelf.

- Each release carries `SHA256SUMS` of its archives and a build provenance
  attestation of them (`gh attestation verify ARCHIVE --repo holgertkey/shelfgauge`;
  the bundle `shelfgauge-vX.Y.Z.sigstore.json` comes with the release for an offline
  check).
- Hub deployment kit (`deploy/hub/`, `docs/HUB.md`): `setup.sh` sets up a Debian 13
  server in one idempotent script (`--check` shows what it would change);
  `update.sh` installs a release after checking its sum and attestation, with a copy
  of the database and a rollback when the hub does not come up; a staging hub next to
  production, and `push-staging.sh` for a build of your own on it; backups (pulled by
  a computer of yours, or pushed with restic) and a site check every 5 minutes.
- `deploy.yml`: a release goes to the staging hub, then, after a reviewer's
  approval, to production, through keys that can only install an attested release on
  their own hub.
- A static Linux binary, `x86_64-unknown-linux-musl`, next to the `linux-gnu` one on
  the GitHub releases: it runs on any x86_64 Linux, including distributions older than
  the glibc 2.39 that the `linux-gnu` binary needs. It uses mimalloc as its allocator.
- A note can be added to a saved quote, or changed, from the Quotes tab of the
  reader (check it, then Note above the list), in the library and in the hub reader.
- The Quotes tab shows the first two lines of each quote and, under them, the first two
  lines of its note. A tap on the quote goes to it in the text; a tap on the note
  opens the whole note in a panel at the bottom, like a footnote of the book. Before,
  a quote with a note showed only the note.
- Notes without a quote: the pencil in the reader's top bar (or `w`) opens a field for
  a note on the place at the top of the page, the place a bookmark would go. Notes
  are listed in the Bookmarks tab under Notes, after the bookmarks, each as the first
  two lines of the note; a tap shows the whole note in the panel at the bottom, with a
  link to the place it was written at. A bookmark becomes a note when a note is
  written to it from the list (check it, then Note), and a note whose text is emptied is a
  bookmark again. On the book card they have their own block, and the Markdown export
  a Notes section. In the library and in the hub reader. A library still on 0.24 shows
  such a note as a bookmark with a note.
- Checkboxes in the reader's Bookmarks and Quotes tabs, and one line of buttons for the
  checked items above the list, next to the page up and down buttons, in place of the
  buttons on each item: Select all, Note (for one item) and Delete (it asks first, and
  deletes several at once); on the Quotes tab Copy, with Export and Delete in a menu
  behind ⋯. The checkboxes are small and drawn like the icons around them; with a
  mouse they stay pale until the pointer is on an item or something is checked. In
  the library and in the hub reader.
- Export and copy of quotes and notes from the reader's Quotes tab, in the library and
  in the hub reader. **Export** gives the book's quotes and notes as a Markdown file
  (`<Authors> — <Title> — quotes.md`): on a phone through the share menu (to Obsidian,
  Notes, a messenger, mail), elsewhere as a download. **Copy** copies the same text.
  With quotes checked, both take only those; one checked quote is copied with its note
  and the book's authors and title, for a message. The text is plain: each quote as it is, its note after it
  starting with `Note:`, a line `***` between records, the notes on places last; no
  links and no bookmarks. It is made on the device, so it works offline too. The
  library's own export files in `.shelfgauge/annotations/` are unchanged.

### Changed

- On the last page of a part, where a page turn moves less than a page and the line to
  read on from is somewhere down the page, that line stays lit three times as long
  (3.6 s instead of 1.2 s; it fades at the same pace). In the library and the hub
  reader.
- The bookmarks, notes and quotes in the reader's lists have no buttons of their own
  any more (Copy, the pencil, ×), only a checkbox: what is done with them is in the line
  of buttons above the list (see Added). Delete asks first.
- Bookmarks are numbered and listed in the order they were made, `Bookmark 2 · 37%`
  with their place in the book (without the percent when it is unknown), and the start
  of the line they point to under it in a smaller, muted line. In the library and in
  the hub reader; the library's export files number them the same way. The counts of
  a book's bookmarks and quotes put the notes without a quote with the bookmarks.
- The reader's top bar has a new order after the search: Aa, the note pencil, the
  bookmark (from the right edge: bookmark, note, Aa, search), in the library and the
  hub reader; Focus mode, shown on a wide screen only, comes after them.
- The book link at the top of the reader's sidebar shows the title and the authors
  under it, a line each across the whole sidebar, cut short with an ellipsis (the
  whole title in its tooltip); the ‹ › buttons that page through the open tab stand
  on a line of their own under it, at the right, and the Quotes tab's Export and Copy
  all at its left while that tab is open, so they stay in sight while the quotes
  scroll. In the hub reader it
  leads to the book's card in Explore when the library's catalog on the device has the
  book, and to the Bookshelf otherwise; in the library it leads to the book's card.
- A book's card in the hub reader's Explore has no ‹ Bookshelf or ‹ Explore line
  above it any more: the Bookshelf and Explore tabs over it lead to the same places.
- The hub reader on a phone has the app's logo again in the top bar, next to the
  sidebar button, leading to the Bookshelf, like the house in the library's reader.
- The search in a book on a phone: a magnifier in the top bar like the buttons next to
  it (blue while a search is on) instead of a field squeezed to the size of a button.
  A tap opens the field over the whole top bar with ✕; Enter searches and closes it,
  so the results are seen; ✕ ends the search. The phone's top bar has narrower edges
  and no gaps between its 44 px buttons, so a reader's eight buttons fit a 360 px
  screen. In the library and in the hub reader.
- Selecting text for a quote on a phone: Quote and Note sit in a bar at the bottom of
  the screen, in place of the status line, instead of a button next to the selection
  that moved with every change and got in the way of the selection handles and the
  browser's menu. Quote keeps the text at once; Note opens a field for a note, with
  the selected text highlighted; ✕ clears the selection. While text is selected the
  reader holds still: no top bar sliding in, no cover over the bottom line, and a tap
  on the text no longer clears the selection. On a desktop the popup at the selection
  has the same two buttons and is shown once the mouse button is up.
- A book marked as finished shows a double check mark (in the accent color) instead
  of the single one, on the book's page in the library and on the hub reader's
  Bookshelf.
- The text size in the reading settings goes from 14 to 28 pixels a pixel at a time,
  15 steps instead of 8 (19, 21, 23, 25, 26 and 27 pixels were missing); 18 pixels
  stays the default.
- Line spacing and Width in the reading settings are set with − and + like the text
  size, showing the value, with eight steps each: line spacing 1.2, 1.3, 1.4, 1.5,
  1.65, 1.75, 1.9, 2; width 448 to 960 pixels, then Full. The line spacing and width
  you had chosen stay as they were.
- The Showcase is called **Explore**: the reader's tab and its messages, the folder
  checkbox **Show in Explore** (sidebar and folder page) and the README. Links and
  settings stay as they are (`/showcase`, `[hub] show_online`).
- `deploy/hub/shelfgauge-hub.service` starts `/usr/local/bin/shelfgauge-hub` (a link
  to the installed version, or the binary itself) instead of
  `/usr/local/bin/shelfgauge`.
- Covers in Explore are uploaded ahead: the library sends the thumbnails of the books
  in Explore to the hub on its own, newest first, a hundred at a time, so they show at
  once, also while its computer is off. They take at most 5 000 thumbnails and 5 % of
  the library's quota on the hub; past that a cover is still made when someone looks
  at it.
- Requests are answered within seconds while the library's computer is on: the hub
  holds the library's check open (up to 25 s) and answers it as soon as a member asks
  for a book or covers, and the reader waits for the answer the same way instead of
  asking every 15 s (only while something is asked for, and not while the page is
  hidden). An older library or hub keeps asking every 30 s.
- Books go to the hub faster: their parts are uploaded four at a time (the book's
  manifest still last), over connections kept between calls.
- Images in books sent to devices are made smaller: an image wider than 1080 pixels
  is scaled to that width (the height follows) and saved as JPEG, or as PNG when it
  has transparency or few colors, a photo turned upright as its camera noted; the
  original is kept when that is not smaller, and for animated GIFs. Camera data (EXIF) goes with the re-encoding. **Settings →
  Server and hub → Images in books sent to devices** (`[hub] images`) keeps the
  originals, or sends books without images (the hub reader then shows each image's
  description in a small box). Copies already on the hub and on the devices stay as
  they are.

### Removed

- The Black theme (too close to Dark): a profile or a hub reader that had it shows
  Dark.

### Fixed

- The search in a book ignores the accents on Latin letters, as the search in the
  library and in the Explore catalog does: `Natasha` finds “Natásha”, `creme` finds
  “crème”, also where the accent is a separate character; `й` is still not `и`. In
  the library and in the hub reader.
- A note changed or a quote, bookmark or note deleted within a second of being made
  or synced through the hub could be lost: the other side kept the previous version.
  A change now always counts as newer than the version before it, in the library and
  in the hub reader.
- In Chrome on Android, the sidebar (the contents, bookmarks and quotes) can be
  scrolled to its end while the browser's address bar is shown: the sidebar and the
  reading settings now end at the visible bottom edge of the screen.
- On a phone, a one-line quote in the Quotes tab is no longer followed by an empty
  line before its note: the finger-sized height goes to the whole item, not to the
  quote and the note each.
- In Chrome on a phone, selecting text from the first word of a paragraph no longer
  puts the start handle far below it (under the paragraph's last hyphenated word): while
  such a selection lasts, that paragraph is shown without automatic hyphenation.
- A long press soon after a tap on a phone no longer loses its selection.
- The cover over the line cut by the bottom edge in focus mode sometimes did not
  appear, and a line faded by the fade above the status line stayed uncovered though
  it read poorly: such a line is covered too (it starts the next page), and the line is
  now found from the text across the whole column (a short line
  of dialogue or a space at a line break no longer hides it), the page turn uses the
  same line, and the cover is placed again once the page is at rest after any scroll,
  after the finger lifts, and when fonts, images or the status line change the layout.
- A page turn on a phone sometimes repeated the last line of a page at the top of the
  next one: when the bottom edge fell into the space between two paragraphs, the page
  moved by a page less one line. The next page now starts with the first line after
  the edge (turning back, the page ends with the last line before it), and a line shown
  whole right at the bottom edge is not shown again either.
- No cover over the bottom line after a page turn back (it covered the line just read,
  which ends the page then); a scroll or a turn forward brings it back.
- A page turn with less than a page left to the end of a part (or to its start,
  turning back) lit a line further on instead of the kept line, the place you read up
  to.
- The reading position is kept to the page, not to the paragraph: the line at the top
  of the screen is saved and Continue reading opens at that line (a long paragraph
  over several pages on a phone used to open at its start). Page turns and reading on
  are saved at once (a turn right before minimizing the browser, or quick turns, were
  lost: a place counted only after 6 seconds there; jumps through the contents, the
  track or links still do); leaving the reader through a link saves first, and the
  book card, Currently reading and the hub reader's Bookshelf show the new place also
  when reached with Back. Opening a book without moving no longer saves the position
  again (an open page could overwrite a newer one from another device). From a
  bookmark, a quote or a search result the position is saved again once you read on a
  page past it, not only in the next part. A turned phone keeps the top line. The hub
  reader sends the position to the library 10 seconds after the last change (was 30).
- Bookmarks go on the same place as the reading position, the line at the top of the
  screen (they used to go on the paragraph, which could start a page or more before),
  and making one saves the reading position there. A bookmark or quote link (the
  reader's sidebar, the book card, the Markdown export) opens its line, not the start
  of its paragraph. On a phone the top bar shown to reach the bookmark button no
  longer moves the place a line or two down (it is measured from the page's top, with
  the header and status line on or off).
- A bookmark without a note is named by the text it points to alone, from its line;
  the section's title (for a text file, often the book's title) is no longer put in
  front of it.

## [0.24.0] - 2026-11-06

Phones get these changes from a hub of this version (the hub serves the reader app);
the hub's routes and the formats do not change. A library sends a book again on a
member's request only from this version on.

### Added

- **The hub as a mailbox.** A hub can keep books only for a few days
  (`publication_expiry_days` set to, say, 3): it then holds the libraries' catalogs,
  shelves, marks and reading positions, and passes the books through. Opening a book
  on the Bookshelf whose copy on the hub is gone, with no copy on the device (a new
  device, a book not opened in time), now asks its library for it at once: the
  reading view says "Asked `<library>` for this book: it comes when its computer is
  on", with the library's online line and how long the hub keeps books, and opens
  the book as soon as the library has sent it again. The library sends a book on the
  member's own Bookshelf even when its folder is not on the Showcase (it went there
  with Read on phone, or by a link to a book the library sent to the hub); another
  member's book, a book no longer in the library or one protected by DRM is refused,
  and the reading view says why. The default stays 0
  (books are kept until deleted).

### Changed

- **Books are downloaded before they open, and kept while they are on the
  Bookshelf.** Opening a book in the hub reader that is not on the device yet shows
  its download first: the title, a progress bar and "`<n>` of `<total>`", with
  **Cancel**; then the book opens at its position. An interrupted download says
  where it stopped (the hub out of reach) and **Try again** fetches only what is
  missing. A device without the space for the whole book says so and does not open
  it (My account → On this device shows what is kept). The copy on the device now
  stays when the hub's copy expires (`publication_expiry_days`): it goes only with
  the book (removed from the Bookshelf on any device, **Delete for everyone** in the
  library, **Remove downloaded books**, signing out) or at once on an operator's
  takedown. When the library sends a book again (for another device), a device
  that has the earlier copy keeps reading it instead of downloading it once more.
- **Smaller books on the hub.** A book sent to the hub, or saved as a book file, no
  longer carries a cover that its text does not show (most FB2 books, Standard Ebooks
  EPUBs), nor any other image its text does not show: the hub reader never showed
  them, and such a cover was often half the book (Standard Ebooks' Pride and
  Prejudice 777 → 364 KB). A cover that is also a picture in the text stays. Books
  sent earlier keep theirs until sent again.

### Fixed

- A book request reaching the library before it noticed that the book's copy on the
  hub had expired (or for a book put on the shelf by a link, whose copy the library
  never checks) was answered with nothing sent; the library now checks the hub first
  and sends the book again.

## [0.23.0] - 2026-11-04

Libraries and hubs of 0.22.0 and 0.23.0 work with each other in any order. Phones get
the finished toggle and Remove from the Bookshelf from a 0.23.0 hub (the hub serves
the reader app); with a 0.22.0 hub they keep the 0.22.0 reader. A 0.22.0 library
takes a book removed on a phone off its shelf but leaves its copy on the hub (until
the hub's expiry or a removal by hand).

### Added

- **Remove from the Bookshelf** in the hub reader: a trash button on the books under
  "On the shelf" (none under "Currently reading": mark the book finished first) takes
  a book off the person's Bookshelf on every device of their account, after a
  confirmation. The copy on this device goes at once; the library takes its copy off
  the hub at its next sync, and keeps the bookmarks, quotes and the reading position,
  so the book comes back with them when it is sent again (Read on phone, Get this
  book on the Showcase, or its book file opened again).
  A book's library ("from …"), its percentage and its buttons are on a line of their
  own under the title and the authors, the buttons at the right.
- **Page numbers** in the reader, the library's and the hub's: while the top bar is
  shown (a tap in the middle of the page, a scroll up), the status line gives the
  page of the book and of the chapter, such as `245 / 1250, 1 / 34`, instead of the
  track and the percentage (only the book's in a book without chapters). Pages follow
  the text size and the screen; the book's total is an estimate that settles as the
  parts are read.

### Changed

- **The finished mark** is a toggle and keeps the progress: the ✓ button marks a
  book finished, pressing it again unmarks it, in the library (on "Currently
  reading" and next to Continue reading on the book card) and in the hub reader (on
  every book with a reading position, also on a phone). **Mark as finished** no
  longer sets the progress to 100 % (books often end with notes and publisher's
  pages, so the real progress was lost), and reading a marked book keeps the mark.
  "Currently reading" and "Family is reading" list the books with a position and no
  mark, whatever their progress: a book read to the end without the mark stays
  there. The statistics count the marks as finished books. Books finished before
  (progress 100 %) count as marked, so they stay off "Currently reading" after the
  upgrade. The library's user data moves to a new schema: a 0.22.0 build does not
  open it.
- The Bookshelf no longer marks books "offline" or "file · offline": books read
  here open without a connection all the same.
- **Bookshelf and Showcase tabs** in the hub reader: the shelf (called Bookshelf now,
  My books before) and the Showcase are two tabs at the top of the page, styled as
  the library's Authors | Folders switch, instead of the Showcase button on the shelf
  (only Bookshelf with all shelves shown at once). The Showcase's lists (Recent,
  Authors, Series, Genres, All books) are tabs of the same style.
- **My account** in the hub reader's top bar shows the account's initials on a color
  of the profile palette, as a profile in the library (the color stays the same for
  an account on every device), instead of a phone icon; a person icon before the
  page knows the account and on a device not signed in.
- **The app's logo** (its icon, a bookshelf) in the hub reader's top bar: before the
  name on a wide screen, alone on a phone instead of the house icon; it leads to the
  Bookshelf. In color, the books in the theme's profile colors as the avatar's; an
  outline one in the reading view, among its other icons. **Open file** is a button with a folder icon in the Bookshelf's top bar,
  next to My account, instead of a button with a line of text above the books.

### Fixed

- The Showcase's "Updated" date no longer ends with two dots in languages whose dates
  end with one of their own (Russian: "1 ноября 2026 г.").

## [0.22.0] - 2026-10-31

Libraries and hubs of 0.21.0 and 0.22.0 work with each other in any order; the
Showcase needs both upgraded (the hub serves the reader that shows it).

### Added

- **Your library on the phone: the Showcase.** Members of a library on a hub browse
  and search a catalog of its books in the reader (**Showcase** on My books): recent
  books, authors, series, genres and all books, a search over titles, authors,
  series and genres that ignores case and accents as the library does, a book card
  with its cover, annotation and facts. At home and away, also offline: the catalog
  is kept on the device (encrypted on the hub under the library key).
- **Get this book**: asks the library, which puts the book on the person's shelf
  within about half a minute while its computer is on (it checks the hub every 30 s)
  and when it is on again otherwise; the card says it waits, and says why when the
  library refuses (not on the Showcase any more, protected by DRM, the library's space
  on the hub full). **Open** and **Download book file** (made on the phone) for a book
  already on the hub.
- **Showcase folders**: in the library's sidebar (Folders), admins of a library on a
  hub have a checkbox next to every folder and zip archive (also on the folder's page
  with **Save**). Every folder is closed until opened; an open folder is open with
  everything in it, also folders added later. A renamed or moved folder closes, and
  the library's root folder page names the marks whose folder is gone (**Forget**).
  The library uploads the catalog after a change (a click, a scan, a book sent) and
  at every sync round, and checks every request against the Showcase as it is now.
- **Is the library online?** The Showcase says when it was last updated and whether
  the library's computer is online now, and a book asked for says "the book comes
  within a minute" while it is (else when the computer was last online).
  **Settings → Server and hub → Show the library's members when this computer is
  online** (`[hub] show_online`, on by default) turns it off.
- **Cover thumbnails** in the Showcase: made by the library (120 px JPEG) when someone
  looks at a book's card, kept on the hub with the book and on the device.
- **The hub keeps the libraries' catalogs** (`hub.sqlite` schema v5), counted in each
  library's `max_bytes`, deleted with the library; `catalog_formats` in `/api/info`.
  A hub older than 0.22.0 keeps none, and the library carries on without one.
- **Hub deployment kit** in `deploy/hub/`: a `Caddyfile` (the domain from
  `SHELFGAUGE_HUB_DOMAIN`, no access log), the systemd unit and a `hub.toml.example`
  with the settings of a public hub; the guide [`docs/HUB.md`](docs/HUB.md) goes from a
  test through ngrok on a laptop to a VPS. The README's hub sections link to them.
- **The hub says what a proxy in front of it needs**: at start, a hub listening on
  loopback with no `[server] allowed_hosts` says to add the proxy's or ngrok's host
  name there (and says when `trusted_proxies` is empty); a request refused by `Host`
  is logged once per name with that hint, no longer on every request.

### Changed

- **The hub trusts `X-Forwarded-For` from loopback by default**:
  `[server] trusted_proxies` defaults to `["127.0.0.1", "::1"]`, so behind Caddy or ngrok on the
  same machine each client has its own budget for signing in, invites and new
  libraries without a line in `hub.toml`. Hubs created before keep the
  `trusted_proxies = []` written into their `hub.toml`, which now means "trust no
  proxy" (all clients share one budget, as before): delete that line to get the new
  default.

- **The only admin password stays while logins with passwords are on** (now or, by
  `config.toml`, at the next start): **Remove password**, making that admin a reader and
  deleting the profile are refused on My profile, Settings → Profiles and in
  `shelfgauge profiles remove-password` / `remove`, with a note saying why. Before, the
  removal went through and shelfgauge did not start the next time. A forgotten password
  is replaced with `shelfgauge profiles set-password NAME`.
- **Search folding moved into `shelfgauge-core`** (`fold`) and the FB2 genre names
  (`format::genres`), shared with the reader; the old paths re-export them, and the
  library's search index stays valid.
- **The reader app's WebAssembly module** grew by about 40 KB compressed (the catalog,
  its search and the genre names).
- **The reader's account databases** are upgraded once (version 2, a store for the
  catalog).

### Fixed

- **Books open behind ngrok's free plan** without its cookie (e.g. when the reader
  starts from its offline copy and never shows ngrok's warning page): the reader sent
  API calls that ngrok answered with that page, and a book failed with "unsupported
  version 15393". The reader now sends ngrok's `ngrok-skip-browser-warning` header,
  takes an HTML answer of something in between (also a Wi-Fi sign-in page) for the hub
  being out of reach and reads offline copies instead, and its Service Worker keeps
  and serves only the hub's ciphertext (copies of such pages kept before are fetched
  again).

## [0.21.0] - 2026-10-29

Upgrade **the library first**, start it once with the old hub still running, **then
the hub** (see "Changed" below).

### Added

- **Family reading through the hub.** A library is put on a hub with a **handle**
  (**My profile → Phone and other devices → Put the library on the hub**); every person
  reading through it has an account of that library with the address `name@handle`
  (e.g. `grandma@smiths`) and a password.
- **Read on phone** on the book card (admins): uploads the book with a progress bar and
  shows its link and QR code; scanned with the owner's phone the first time, it also
  signs that phone in (**Pair a new phone with this book** later). Every member of the
  library opens the link, sent by any means; nobody else does.
- **Invite someone** (Settings → Profiles): a link and a QR code that work from any
  network. The person chooses their name, a password, how they appear and a colour, and
  reads at once; their profile in the library takes that name and colour. **Reset
  password** (a link that keeps the address, books and notes), **Sign out all
  devices**, **Invite again** for an account that left or expired, and **Remove**
  (deletes the account on the hub). The admin sees each member's address, devices and
  last sync. Invited people read only through the hub: they are not on the computer's
  profile picker.
- **The library key**: books and book files are sealed under one key of the library, so
  they open on every member's device. **Change library key** seals new books under a
  new one, delivered to every member automatically.
- In the reader on the phone: **Sign in** with the address and the password (up to 5
  devices per account; at the limit the page lists the devices to remove one), **My
  account** with the account's devices (**Remove**), **Change password**, **Change
  name**, **Leave library** and **Sign out**; a notice when a device is added or the
  password is changed elsewhere; several libraries in one browser with a switcher and
  **All shelves**.
- **Settings → Server and hub**, on the library's computer only: the address and port,
  other host names, logins from other devices, remote admin, the hub's address, the
  library's name and the sync interval, saved into `config.toml` (comments kept) with
  **Restart shelfgauge**; **Change handle** on the same page.
- **Delete for everyone** on the book card deletes the book on the hub for every member
  (their readers then say it is no longer on the hub).
- `hub.toml`: `[passwords]` (Argon2id cost of new passwords; only raised, never below
  19 MiB and 2 iterations), `[libraries] member_invite_max_days`.

### Changed

- **Accounts of 0.18–0.20 are not carried over**, nor their publications and book
  files: the library publishes the books again and invites its members. A library
  0.21.0 pulls the marks made on phones from each old account once more, then forgets
  it. The hub refuses to start on a database with old accounts and offers
  `shelfgauge hub migrate --data <dir>` (deletes accounts, devices, publications and
  marks; takedowns stay). Phones that read through the old hub delete their old state
  once and say so.
- `hub.toml`: `[accounts]` is now `[libraries]` (`max_libraries`,
  `new_libraries_per_address_per_day`, `expiry_days`); an `[accounts]` section is
  refused with a hint. `[quotas]` `max_bytes` and `max_publications` count per
  library (its books and all its members' marks); `max_devices` is per account and
  defaults to 5. `shelfgauge hub accounts` and `delete-account` are now
  `hub libraries` and `delete-library`; `hub quota` takes a library's number and has no
  `--max-devices` any more (devices count per account, `[quotas] max_devices`).
- The hub's database is schema version 4; the library's user data is version 6.
- Publication format 2 and book files of format 2 (the book key travels in the
  manifest, sealed under the library key); older ones are refused with "made by an
  older shelfgauge".
- The reader's **This device** page is now **My account**.

### Removed

- Recovery codes, **Join your account** and **Leave the hub account**: a forgotten
  password is reset through the library's admin.
- Pairing links for every profile's devices: members sign in; only the owner's phone
  pairs by QR code.

## [0.20.0] - 2026-10-25

### Added

- **This device** in the reader on your phone: the button at the right of the top bar
  on My books shows which library the device is paired with, the device's name, when it last
  synced and how many changes wait to be sent (with **Update now**), how many books
  it keeps offline and how much space they take (with **Remove downloaded books**;
  books opened from book files stay), your account's usage on the hub, and the hub's
  address and version. **Forget this device** sends the marks made there, unpairs it
  on the hub and removes its books, marks and keys; without a connection it warns
  about unsent changes first. The page opens offline.

- **Running a public hub**: `[server] trusted_proxies` in `hub.toml` lets the hub
  count its limits per client behind a reverse proxy (from `X-Forwarded-For`; an IPv6
  address counts by its /64); with open registration a client address creates at
  most `new_accounts_per_address_per_day` accounts (3); `max_total_bytes` caps what
  all accounts store together (beyond it the hub takes no new books or marks, and
  `/api/info` says `accepting: false`); `account_expiry_days` deletes accounts not
  used for that long.
- `shelfgauge hub quota <number>` gives one account its own quotas, and
  `shelfgauge hub delete-account <number>` deletes an account with everything it stores.
- `[operator]` in `hub.toml`: who runs the hub, a contact for abuse reports and a
  terms of use file, shown at `/terms` and on the reader's **This device** page.
- `shelfgauge hub check <url>` compares the reader app a hub serves, file by file,
  with the one built into the program.
- README: **Running a public hub** (server, HTTPS, a systemd unit, limits, terms,
  backups, monitoring).

### Changed

- Behind a reverse proxy listed in `trusted_proxies`, the hub's per-address limits no
  longer share one budget for all clients.
- **Upgrading a hub with open registration**: the new limit of 3 accounts per client
  address and day applies without a new `hub.toml` line. Behind a proxy on the same
  machine without `trusted_proxies`, all clients share that budget, so the whole hub
  takes 3 new accounts a day: set `trusted_proxies` (or
  `new_accounts_per_address_per_day = 0`). Invite-only hubs are not affected.
- IPv6 clients now share the per-address limits per /64 network, also when they
  connect directly.
- The hub's database is upgraded to schema version 3 (own quotas, the stored total);
  a hub of 0.18 or 0.19 migrates on start and keeps its accounts and books.

### Fixed

- The reader installs as an app on Android: its manifest lists 192 and 512 pixel PNG
  icons (Chrome had offered only a shortcut), and an iPhone or iPad home screen gets
  the icon too.

## [0.19.0] - 2026-10-24

### Added

- **Book files** (`.sgbook`): **Download book file** on the book card (with a hub
  account) writes the book into one encrypted file with its bookmarks, quotes and
  reading position; the hub keeps no copy. The reader on your paired devices opens it
  with **Open file** or drag and drop, by double-click in an installed reader on
  desktop Chrome or Edge, and through **Share** on Android; it reads offline from the
  start and syncs marks as usual. A file opens only on the account's devices (another
  account's file is refused without decrypting anything); DRM-protected books are
  never exported; a renamed `.sgb` file opens too.

### Changed

- The hub client's `sync::sync_once`, `sync::pull` and `merge::apply` take the
  library's name: a book a device puts back on the shelf by opening its file stays
  this library's.
- The hub reader's browser database is upgraded to version 3 (book file copies);
  marks and pairing are kept.

## [0.18.0] - 2026-10-23

### Added

- **Hub server** (`shelfgauge hub --data <dir>`): anonymous accounts registered with
  one-time invite codes (`shelfgauge hub invite`), device tokens, pairing and recovery,
  encrypted publications and sync records, per-account quotas, rate limits, expiry of
  unopened publications and `shelfgauge hub takedown`, `shelfgauge hub accounts`. It
  stores only ciphertext and runs behind a reverse proxy with HTTPS (README, "Running
  a hub").
- **Phone and other devices** (My profile; `[hub] url` in `config.toml`): a profile
  creates an anonymous account on a hub (with an invite code) and gets a recovery code
  (text and QR code) with which another library joins the same account; pairs devices
  with a one-time QR code that carries the account key only in the part of the link
  no server sees; lists the account's libraries and devices and removes one; leaves
  the account.
- **Open on phone** on the book card (with a hub account): the book goes on your hub
  shelf as an encrypted copy, with its bookmarks, quotes and reading position, and a
  link and QR code that open only on your paired devices. **Remove from shelf**
  deletes the hub's copy and its marks there (those in the library stay); a copy the
  hub deleted after a long time unopened can be published again. Books protected by
  DRM never leave the library.
- **Sync with the hub**: bookmarks, quotes, notes and reading positions of the books on
  your shelf sync in both directions between the libraries and devices of your
  account, in the background (every few minutes and soon after a change; **Sync now**
  on the hub page). The newest change wins, also a deletion; marks of books a library
  does not have are kept while the book is on the shelf, and attach when it appears.
  The library's Markdown export follows.
- **Reading on your phone**: the hub's reader app, in any browser on a paired device.
  Pairing scans the QR code from the library; the shelf lists the books of your
  account ("Currently reading" first, with the library each comes from); a book reads
  as in the library — the same rendering (the library's own code, compiled to
  WebAssembly), contents, notes in a panel, the status line, reading settings, search
  in the book — with bookmarks, quotes and notes made on the phone and the reading
  position, synced with your libraries. Books opened once are kept on the device and
  open offline, also when the hub is down; marks made meanwhile sync later. The app
  can be added to the home screen. Unpaired browsers see no content.

## [0.17.0] - 2026-10-22

### Added

- The **publication format** for the planned hub (internal, nothing is uploaded yet):
  a book becomes a manifest, one blob per reading part and one per image, each
  compressed, padded to a size sequence that hides the book's size, and encrypted with
  AES-256-GCM under a key of its own. The core crate decodes and renders it exactly as
  the server renders the book. DRM-protected books are never published.

### Changed

- **Reading on a phone**: phones always read in focus mode; taps on the left and
  right sides of the screen turn pages, pages are aligned to whole lines (a page at
  rest shows no cut line at the bottom), the text slides when turning and the line
  kept from the previous page is lit briefly. The sidebar opens over the text and
  closes after a jump. A tap just beside a link opens the link instead of turning the
  page.
- The running head shows the current chapter, so the status line keeps its length;
  the status line of the notes shows 100 %, and it stays in place in Firefox on
  Android when the toolbar shows.
- **Back to text** after following a link (e.g. to a note) has no arrow any more, and
  it disappears once you read on past the link target; the reading position is kept
  until then.
- The startup errors that ask for a first admin password name My profile beside the
  CLI command.
- The repository is now a Cargo workspace of two crates with one version: the program
  `shelfgauge` and the new library crate **`shelfgauge-core`** (the book model, the
  split into reading parts, HTML rendering, the rendered text, anchors and search
  within a book), which also builds for WebAssembly so the planned hub reader can
  render books exactly as the server does. Nothing changes for users:
  `cargo install shelfgauge` installs the same program, and `shelfgauge` keeps its module paths.

## [0.16.0] - 2026-10-20

### Added

- **Remote access with password login**: with `auth = "password"` in the `[server]`
  section of `config.toml`, each person logs into their own profile with its password
  from a phone or another computer (over Tailscale / WireGuard, or through a reverse
  proxy with HTTPS). On the computer with the library nothing changes: no password is
  asked there, and PINs work as before. The README's "Remote access" section has
  recipes for Tailscale, Caddy and nginx.
- An optional **password** per profile (10 to 128 characters, Unicode-normalized,
  stored as an argon2id hash), set on My profile or with
  `shelfgauge profiles set-password NAME`; `remove-password NAME` and Settings →
  Profiles remove it. The PIN is for this computer, the password for other devices; a
  PIN is never accepted from another device.
- **Login page** (`/login`): the profiles with a password, a password form with
  "Remember this device" (about 400 days, else until the browser closes), **Sign out**
  in the avatar menu. After 5 wrong passwords a profile is locked for 30 seconds,
  doubling up to 15 minutes; a device is refused for 15 minutes after 20 failed logins.
- `remote_admin` in `[server]` (off by default): whether admins may use the settings
  page, rescans and profile management from other devices.
- **Notes in a panel**: a note link shows the note at the bottom of the screen without
  leaving the page; "Open in notes" goes to the notes. After it, or any other link in
  the text to another place in the book, "↩ Back to text" in the status line (and above
  the text) returns to where you were reading.
- **Page turns on phones and tablets**: a swipe to the left or a double tap on the
  right half of the screen turns to the next page, a swipe to the right or a double tap
  on the left half to the previous one; at the end of a chapter the next one opens, at
  its start the previous one at its end. Scrolling with a finger stays as it was.
- **Phones**: touch targets of at least 44 px, the sidebar as an overlay that a tap
  beside it closes, a house icon in the top bar that leads to the library page, a top bar that keeps room for the search field (focus mode is in the
  Aa panel there; every book opens in focus mode, with the status line of the position
  and the marks), quoting with the touch selection (the Quote button keeps clear of the
  selection handles), and room for notches and the home indicator.

### Changed

- A request through a name from `allowed_hosts`, or with a header that reverse proxies
  add (`X-Forwarded-For`, `Forwarded`, `X-Forwarded-Host`, `X-Real-IP`,
  `Tailscale-User-Login`), now counts as coming from another device: it needs
  `auth = "password"` and a login, and is refused with a hint otherwise. **Before
  upgrading** a library that is used through a reverse proxy, set a password for an
  admin profile (`shelfgauge profiles set-password NAME`) and `auth = "password"`.
- `bind` may be a non-loopback address with `auth = "password"`; shelfgauge then
  refuses to start while no admin profile has a password.
- The library page shows the library folder only on the computer with the library.
- `shelfgauge profiles list` shows whether a profile has a password.
- Focus mode keeps the top bar on a page shorter than the window (such a page cannot
  be scrolled up to bring it back).
- `userdata.sqlite` schema version 4 (migrated automatically; sessions from before stay
  valid on this computer only).

### Security

- Requests through a reverse proxy are no longer served without a login (see Changed).
- Forwarded headers are never trusted: they can only make a request "remote". The
  login cookie is `Secure` when the browser uses `https://`, judged by the `Origin` of
  the login, no longer by `X-Forwarded-Proto`.
- Passwords, login forms and session tokens are never logged; requests from other
  devices are marked `remote=true` in the request log.

## [0.15.0] - 2026-10-19

### Added

- **Profiles**: several people can share one library, each with their own bookmarks,
  quotes, reading places, "Currently reading", theme and reading settings. With one
  profile nothing changes: your data belongs to the owner profile ("Me" until
  renamed). An admin adds profiles under Settings → Profiles; then each browser asks
  "Who is reading?" (a picker with round avatars) and remembers the choice; the avatar
  menu in the top bar has My profile and Switch profile.
- An optional **PIN** per profile (4 to 8 digits, stored as an argon2id hash): after 5
  wrong tries the profile is locked for 30 seconds, doubling up to 15 minutes. Each
  person can set, change or remove their PIN; an admin can remove another profile's
  PIN. A PIN is not authentication: it keeps family members apart and does not allow
  listening on a non-loopback address.
- **Roles**: admins change the settings, rescan and manage profiles; readers read and
  annotate (the admin pages answer 403, and the gear and Rescan are hidden).
- **My profile** (`/profile`): name, color, PIN, the theme, a reset of the reading
  settings, "Sign out on other devices" and "Show my reading to the other profiles".
- **Profile colors**: eight colors for every theme, used for the avatar and as the
  accent of links and buttons; color 0 is each theme's own accent.
- **Family activity** (off by default): "Family is reading" on the library page and
  "Also reading" on the book card show the books of the profiles that share their
  reading; never bookmarks, quotes or notes.
- `shelfgauge profiles list`, `add NAME [--admin]`, `remove NAME [--yes]` and
  `reset-pin NAME`; `shelfgauge annotations export --profile NAME`.

### Changed

- The theme and the reading settings are saved in the profile instead of the browser,
  so they are the same on every device; settings that a browser kept before are taken
  over once. The settings page's "This browser" section keeps the sidebar and focus
  mode resets; the theme and the reading settings moved to My profile.
- The Markdown export of profiles other than the owner goes to
  `.shelfgauge/annotations/profiles/<name> (<id>)/`; the owner's stays in
  `.shelfgauge/annotations/`.
- The statistics page shows the current profile's reading ("Your reading").
- Request log lines carry the profile id (`profile=2`); profile names, PINs and session
  tokens are never logged.
- `userdata.sqlite` schema version 3 (migrated automatically; older shelfgauge
  versions cannot open it afterwards).

## [0.14.0] - 2026-10-18

### Added

- **Request logging**: every HTTP request runs under a short id with its method and
  route template (never the query string); it ends with a line with the status and
  latency. Failed requests (5xx) are logged as warnings and requests slower than one
  second as "slow request" at the default level, the rest with `-v`. Lines logged
  while a request is handled, also on worker and parser threads, carry its id.
- The "Internal error" page shows the request's error id to look up in the log.
- `--log-format json`: one JSON object per line, with the request and book spans as
  fields, for log collectors.
- With `-vv`/`--trace`, the duration of the expensive steps (scan phases, loading and
  parsing a book, search in the book, statistics, re-attaching annotations).
- Background scans log in a `scan{trigger}` span (`startup`, `rescan`, `reread`,
  `cli`).

### Changed

- A panic in a request handler is answered with the internal error page instead of a
  dropped connection; panics are logged through the log (with the request id) instead
  of the default panic message.
- Colours in the log only on a terminal and never when `NO_COLOR` is set.
- Log lines use fields (`book_id=7 error=…`) instead of values in the message;
  untrusted values (archive entry names, headers, parser messages) are escaped, so they
  cannot start a forged log line. Logs never contain query strings, request bodies or
  credentials, and name books by id or library-relative path.
- Release builds use link-time optimization with one codegen unit and strip symbols:
  the binary is about a third smaller (about 10 MB on Linux instead of 14.7 MB).

## [0.13.0] - 2026-10-18

### Added

- **Settings page** (`/settings`, the gear in the top bar, also in reading mode):
  change `[library]`, `[reader]`, `[annotations]` and `[scan]` from the browser.
  `config.toml` is edited in place: comments, key order and unknown keys are kept and
  only changed keys are written; the values are checked as at startup (errors are
  shown at their field) and the file is written atomically. A save is refused when the
  file was changed since the page was opened. `[library]`, `[reader]` and
  `[annotations]` apply at once, `[scan]` at the next scan; the page tells how many
  books a change would remove from the index and offers **Rescan now**. `[server]` is
  shown read-only, with the command-line overrides.
- *This browser* on the settings page: the theme, and resetting the reading settings,
  the sidebar (width, hidden state, scroll position, Authors/Folders) and focus mode.
- Maintenance on the settings page: **Re-read all books** (a scan that parses every
  book again, also unchanged ones), clear the content cache, export the annotations
  (as `shelfgauge annotations export`), clear "Currently reading".
- *About* on the settings page: version, library and config paths, the sizes of the
  index, the annotations database and the caches, the last scan, and unknown keys in
  `config.toml`.

### Changed

- The body limit of annotation writes follows the current `max_note_length`.
- On narrow screens the theme menu leaves the top bar (it is on the settings page and
  in the reader's **Aa** panel; `t` still switches the theme).

## [0.12.0] - 2026-10-17

### Added

- **Library statistics** (`/stats`, linked from the library page): books, authors,
  series, genres and the size on disk (with the part in zip archives); bars for
  formats, languages, genres, the top series and authors; the state of the index (the
  last scan, books that could not be read, DRM, duplicates, books without a cover or an
  author); reading and quotes (books in progress and finished, bookmarks, quotes and
  the latest three). Every figure with a list behind it links to it.
- Book lists behind the figures: `/books?format=`, `?language=`, `?genre=`,
  `?missing=cover` and `?missing=author`, by title, with pages.
- **Duplicates** (`/duplicates`), reported and never merged or hidden: identical
  copies (the same content in several files, across plain files and zip archives) and
  books that are possibly the same book (the same title and authors, different
  contents, e.g. an FB2 and an EPUB).
- **Books that could not be read** (`/errors`): the web version of
  `shelfgauge errors`, with the books protected by DRM listed separately.
- FB2 genres are shown by name ("Fantasy" for `sf_fantasy`) on the book card and the
  statistics, and link to the list of the genre's books; unknown codes and EPUB
  subjects are shown as they are.
- The library page shows the books added last with their covers, one line of figures
  (books, authors, size on disk) and a notice when books could not be read, are
  protected by DRM or have identical copies.

### Changed

- The library page is reworked: "Currently reading" shows cards with the cover, a
  progress bar and a **Continue** button; an empty library shows the supported formats
  (FB2, EPUB, TXT, `.fbz`, optional HTML) and the Rescan button; the keyboard
  shortcuts (updated with the keys of 0.11.0) are collapsed under "Keyboard
  shortcuts".
- The index schema is now version 4 (scans history, a CRC32 for plain files, an index
  on titles). **The first scan after the upgrade reads every plain book file once more**
  to compute its CRC32 (files are not parsed again; on a large library on a slow disk
  this takes a while). Older versions of shelfgauge cannot open the upgraded index.

## [0.11.0] - 2026-10-16

### Added

- Search within the open book: in reading mode the top bar's search field (`/` or `s`)
  finds a word or phrase anywhere in the book as you type, ignoring case, `ё`/`е`, soft
  hyphens and line breaks. Results appear in a sidebar tab (shown only while there is a
  query) labelled with a magnifier and the number of matches, grouped by chapter (notes as "Notes"), with the text around
  each match; they lead to the place, where the matches on the page are highlighted.
  `n` / `Shift+N` go to the next or previous result across parts, `Esc` leaves the
  search field and then clears the search. At most 500 results are listed (a note
  after them gives the total). Following a result does not move the reading
  position. Works without JavaScript too (the form
  opens the read page with the results). Full-text search across the library is not
  planned.
- `shelfgauge errors [PATH]` lists the books that could not be read at the last scan,
  one `path: reason` line per book.
- `--trace` as the long form of `-vv` (trace logging).

### Changed

- The Markdown export writes quotes, notes and the "place not found" notice as plain
  text paragraphs instead of `>` block quotes, and replaces no-break spaces with plain
  ones (some editors show them as visible characters).
- The paragraph a link leads to (contents, bookmarks, quotes, the status line's track)
  is highlighted only briefly: the highlight fades out instead of staying.
- Contents marks only the current section (the one at the top of the screen, followed
  while scrolling) instead of every entry of the current part.
- The Quote button on a text selection uses the accent color.
- A book without a table of contents has no Contents tab.
- The Bookmarks tab no longer has a "Bookmark this place" button; `b` and the top-bar
  button bookmark the place.
- The reader's sidebar tabs are a bit smaller, so four fit in a row. The book link and
  the tabs stay at the top while the sidebar scrolls, and `‹ ›` buttons next to the
  book link page through the open tab (like Page Up / Page Down).
- In reading mode the top bar's search field searches the open book (on library pages
  it searches the library as before).

### Fixed

- Plain text books in UTF-16 without a byte order mark (LE or BE) are recognized by
  their line breaks and spaces instead of being misread as a legacy code page. The
  content cache is rebuilt (`PARSER_VERSION` 4).

## [0.10.0] - 2026-10-15

### Added

- HTML books (`.html`, `.htm`, `.xhtml`), plain and inside `.zip` archives, when
  `"html"` is added to `[scan] formats` (off by default, as most HTML files are not
  books). Pages are parsed like a browser does (html5ever), in the encoding of their
  `<meta charset>` (checked against the bytes) or a detected one (windows-1251, KOI8-R
  ...). Scripts, styles, forms, page numbers and link-only navigation are left out. A
  lib.ru page holding the whole text in a `<pre>` is read like a text file
  (paragraphs, verse, volumes and chapters). Sections come from the headings, with
  part-like headings (`BOOK ONE`, `ЧАСТЬ ПЕРВАЯ`) above chapters of the same level;
  links within the page work. Title, authors, language and description come from
  Dublin Core metas, `<meta name="author">`/`"description"`, `<html lang>` or the
  `<title>` (`Author. Title`, Project Gutenberg titles). Pages with less than 5 000
  characters of text or mostly links are not books. Pictures are not shown yet.

### Changed

- The XHTML conversion of EPUB moved to a module shared with HTML; EPUB books are read
  exactly as before.

## [0.9.0] - 2026-10-15

### Added

- Plain text books (`.txt`), plain and inside `.zip` archives, indexed by default. The
  encoding is detected (UTF-8 with or without a BOM, UTF-16 with a BOM, windows-1251,
  KOI8-R, CP866 and other code pages). Paragraphs are found per file: indented
  paragraphs (lib.ru), blank-line separated hard-wrapped blocks (Project Gutenberg) or
  one paragraph per line; verse keeps its line breaks and `* * *` lines become rules.
  Lines such as `Глава 1`, `CHAPTER IV`, `ЧАСТЬ ПЕРВАЯ` or `FIRST EPILOGUE` become
  chapters and parts (a table of contents made of such lines stays text); a book
  without them is split by size for reading. The title, and the author for
  `Author - Title.txt`, come from the file name.
- Zipped FB2 books: `.fbz` files, and `.fb2` files that are really zip archives.
- `[scan] formats` lists the formats to index (default `["fb2", "epub", "txt"]`); books
  of a format taken off the list are removed at the next scan and come back with their
  ids when it is listed again.
- Files that are not books — text files under 2 000 characters or named like
  `readme.txt`, `license.txt` — are skipped without an error; `shelfgauge scan` reports
  them as "not books".

### Changed

- Books that failed to parse are parsed again once by the new parser version (zipped
  `.fb2` files that used to fail now open).

## [0.8.0] - 2026-10-15

### Added

- EPUB books (EPUB 2.0.1 and 3.x), as plain `.epub` files and inside `.zip` archives:
  metadata (title, authors with their sort names, series from EPUB 3 collections or
  Calibre, subjects as genres, the description as annotation, language, cover), and
  the text in the reader. The table of contents comes from the navigation document
  (the NCX in EPUB 2), else from the headings; a chapter whose heading is missing gets
  its title from the table of contents. Footnotes (`aside` and other elements marked as
  notes), endnote sections and non-linear documents are collected in a notes section
  after the text, and note references and links between the book's files lead to the
  right place. Lists (also nested), preformatted text, horizontal rules and line breaks
  are shown; stylesheets, embedded fonts and scripts are not used, and only raster
  images are shown (never SVG). Real-world XHTML is accepted: HTML named entities such
  as `&nbsp;`, a DOCTYPE, an undeclared `epub:` prefix, unbalanced tags.
- DRM-protected EPUBs (Adobe ADEPT, Readium LCP, Apple FairPlay) are indexed with their
  readable metadata and get the status "Protected by DRM": marked "DRM" in lists,
  explained on the book card and in the reader, never opened, never decrypted, not
  counted as broken and not parsed again on upgrades. EPUB font obfuscation is not DRM.

### Changed

- The index gets schema version 3 (the `protected` status, and the formats each archive
  was listed for); the update runs on the first start and keeps the index. The first
  scan after it lists every `.zip` archive again (without unpacking known books), so
  EPUB books in archives indexed before are found. The content cache is rebuilt (`PARSER_VERSION` 2);
  block numbers of FB2 books do not change, so links, bookmarks and quotes keep working.

### Fixed

- Browser reader views (Firefox Reader View and the like) no longer take an epigraph's
  or a poem's author line for the book's author and cut it out of the text: the
  reading page names the title and authors in `<meta>` tags, and the line's class no
  longer contains `author`.
- Reading pages carry the book's language (`<html lang>`, from the book's metadata when
  it is a valid tag), so the browser hyphenates the text and reader views read it aloud
  in the right language; the UI around the text stays marked as English.

## [0.7.0] - 2026-10-14

### Added

- Reader settings: an **Aa** panel in the reader's top bar sets the font (sans or a
  serif system font stack with Cyrillic-capable faces first; no bundled fonts), text
  size (14–28px; keys `-`, `+`, `0`), line spacing, column width (up to the full
  window) and alignment (left or justified) of the book text, and shows the color themes
  as swatches; **Defaults** resets them. Settings are kept per browser, applied before
  the page is drawn, and a change keeps the place at the top of the screen.
- Focus mode (`f` or a top-bar button): hides the sidebar and the top bar, which slides
  back on scroll up or at the top edge of the window; `Esc`, `f` or the sidebar button
  leave it. It is remembered across books. A thin running head shows the authors and
  title, a status line the current chapter and the reading progress in the whole book
  (the book card's figure, updated while scrolling); a checkbox in **Aa** turns them off.
  A thin line in the status line maps the whole book: faint chapter ticks, bookmark
  ticks and the current position; hovering shows the percentage and chapter, a click
  (a second tap on touch screens) jumps there, and Back returns. Reading mode accepts
  `?progress=` (ten-thousandths of the main text) for such jumps.
- A `black` theme (true black, for OLED screens).

### Fixed

- Top-bar buttons that need JavaScript (e.g. the bookmark button) are hidden without it.
- A long chapter cut by `reader.max_part_size` no longer ends in a tiny extra piece
  (e.g. "Chapter (3/3)" holding a single line): it is cut into as few pieces as the limit
  allows, of about equal size. In `split = "size"`, a part shorter than a quarter of
  `part_size` (the end of a body, or the rest before a very large block) joins its
  neighbour. Links with `?part=N` may point to a different part; block links (`?at=`),
  bookmarks, quotes and the reading position are not affected.

## [0.6.0] - 2026-10-13

### Added

- Bookmarks and quotes: select text in the reader and choose **Quote** to keep it with
  an optional note; press `b` (or use the top-bar button, or "Bookmark this place" in
  the sidebar) to bookmark the place at the top of the screen. Saved quotes are
  highlighted in the text (CSS Custom Highlight API, with a `<mark>` fallback). The
  text of a quote is immutable, its note editable.
- Reader sidebar tabs **Contents | Bookmarks | Quotes** and two collapsed lists on the
  book card, with note editing and deleting through plain forms; all lists are rendered
  by the server and work without JavaScript.
- Reading position: saved while reading (after scrolling stops and a dwell time; never
  in notes, never for a page opened from a bookmark or mark link, `from=mark`); the book
  card offers **Continue reading** / **Read from the start** and shows the progress.
  `reader.remember_position` turns it off.
- **Currently reading** on the library page: unfinished books, most recently read
  first, with progress and a **Continue** link; each can be marked as finished, and
  **Clear list** empties the list without forgetting where you stopped (a book comes
  back when you read it again). Its length is `library.reading_list_size` (10).
- Annotations are stored in `.shelfgauge/userdata.sqlite` (separate from the index,
  own migrations, UUIDs, soft deletes) and belong to the book's content, so they survive
  rescans, moves and renames. When a book file is replaced or moved between a plain file
  and an archive, they are re-attached when the book is opened if at least 80 % of the
  quotes are found in it (the others are listed as "place not found"). Annotations of a
  book removed from the library are deleted after a complete scan, restored if the book
  comes back and purged after `annotations.removed_book_retention_days`.
- Markdown export, one file per book in `.shelfgauge/annotations/`, kept up to date
  after every change (one way: edits to the files are overwritten);
  `shelfgauge annotations export [PATH]` rewrites all files and removes stale generated
  ones.
- Config: `[annotations]` with `max_text_length`, `max_note_length` (10 000 characters
  each by default) and `removed_book_retention_days` (30); `reader.remember_position`.

## [0.5.0] - 2026-10-12

### Added

- FB2 books with unbalanced tags (a stray close tag such as `</section>`, unclosed
  elements, a truncated end) are repaired and parsed instead of failing; comments,
  CDATA and attribute values are left untouched and all parser limits still apply.
- Books that failed to parse with an older parser are parsed again by the next scan
  (schema v2: `books.parser_version`), so parser improvements reach existing libraries
  without touching the files.
- In-tree mutation fuzzer (`tests/mutation.rs`): corrupted FB2 files through parse →
  split → render and corrupted zip archives through listing and reading must never
  panic; `SHELFGAUGE_FUZZ_ITERATIONS` / `SHELFGAUGE_FUZZ_SEED` for long runs.
- Release workflow: pushing a version tag (`v0.5.0`) checks that it matches
  `Cargo.toml`, runs the tests, builds binaries for Linux, Windows and macOS, creates
  the GitHub release (with a short note linking to `CHANGELOG.md`) and publishes the
  crate to crates.io (needs the `CARGO_REGISTRY_TOKEN` secret).
- `reader.max_part_size` (default 300 000 characters, `0` = off): in every split mode a
  longer part, e.g. a book without chapters, is cut into equal pieces between whole
  blocks ("Title (1/3)", ...) instead of becoming one huge page (a 200 MB book used to
  render as a single 212 MB page).
- The sidebar can be resized by dragging its border (or with `←`/`→` on the focused
  border; double-click restores the default); the width is remembered per browser.
- README: installation, configuration reference (checked against the default config by a
  test), remote access via SSH tunnel or an authenticating reverse proxy, legal note.

### Changed

- The author list and author pages are 3–10 times faster on large libraries (the list
  walks the authors index instead of grouping every book-author link).
- Huge archives are scanned in at most `threads × 4` jobs: an archive with 200 000
  entries took 219 s, now 41 s.
- The index is upgraded to schema version 2 when a library is opened; afterwards 0.4.0
  and older builds refuse it ("created by a newer version").
- Parser log lines name the book (e.g. which book was repaired).

### Security

- Error messages stored for books and shown in the UI no longer contain absolute server
  paths, only library-relative ones.

## [0.4.0] - 2026-10-12

### Added

- Reading mode: `/book/<id>/read` shows one part of a book as semantic HTML (sections,
  titles, epigraphs, poems, cites, tables, images, notes), with prev/next links, `←`/`→`
  keys, reading typography and the book's table of contents in the sidebar (entries of
  the current part highlighted). The book card has a Read button.
- Splitting into parts (`render::split`) per `[reader]`: `none`, `section` (sections up
  to `section_depth`; parts of only titles and small untitled parts such as a
  copyright notice or an epigraph join the next part) or `size` (about `part_size`
  characters). Parts
  are cut only between whole blocks, every block is in exactly one part, and a notes
  body is never split per note.
- Deep links: `?at=b<n>` redirects to the part with that block and scrolls to it;
  every rendered block has `id="b<n>"` independent of the split setting.
- HTML rendering (`render::html`): all text escaped; internal links resolved to block
  IDs (source anchors never become HTML ids); external links only for `http`, `https`
  and `mailto`; table alignment by classes.
- Content loading (`render::load`): parsed content is cached in
  `.shelfgauge/content/` keyed by the indexed content identity; a file changed or gone
  since the last scan shows the "rescan" page, an unparsable book a "cannot read" page
  with the reason. The last few books are also kept in memory.
- Book images at `/book/<id>/image/<image-id>`, only for known raster types, with
  immutable caching per book version.

## [0.3.0] - 2026-10-12

### Added

- Library mode UI: an mdBook-like layout with a top bar (search, theme, rescan), a
  collapsible, responsive sidebar and the main area; hand-written CSS with a system
  font stack, own inline SVG icons and five themes (auto, light, dark, sepia, navy)
  remembered per browser.
- Sidebar by author (alphabetical, paged by `library.page_size`, filtered by name
  prefix; an author expands to their books grouped by series) or by folder (lazy
  directory tree, zip archives as folders), switched with a tab or `m` and remembered
  in a cookie. Levels are loaded as server-rendered fragments; the current author,
  folder or book is revealed and highlighted on every page.
- Pages: library overview, author index, author, folder (with breadcrumbs), book card
  (cover, authors, series, genres, language, location, annotation; error, removed and
  missing-file notices with a rescan button) and full-text search with paging. Every
  page works without JavaScript.
- Covers served by book id from the cache, only for known image types, with immutable
  caching per book version.
- Scan progress banner: polled from `GET /scan/status` (JSON) while a scan runs;
  Rescan starts a scan in place.
- Keyboard shortcuts: `/` or `s` search, `t` next theme, `m` sidebar mode, `Esc`.
- Storage: `count_books`, `author_by_id`, `author_index`, `folder_book_index`; folder
  listings page their books.
- Web server (`web`): axum on a tokio runtime; `shelfgauge [PATH]` binds the fixed port
  (a busy port is a clear error), serves the index through the read pool and scans in
  the background (`--no-scan` to skip); Ctrl+C shuts down gracefully, letting the scan
  commit its current batch (a second Ctrl+C exits at once).
- Security: `Host` allowlist (`localhost`, `127.0.0.1`, `[::1]` with the port, the bind
  address, `server.allowed_hosts`) against DNS rebinding; an allowed `Origin` is
  required for every state-changing request; a non-loopback `bind` is refused while
  there is no authentication; read/admin route groups with an authentication slot;
  CSP, `nosniff`, `X-Frame-Options` and `Referrer-Policy` headers.
- `server.base_path` applied to all routes and generated URLs through one URL helper.
- Embedded assets (`rust-embed`) with content-hash URLs, `ETag`/304 and immutable
  caching; askama base layout (top bar, sidebar, main area) and error pages (404, 500,
  "file not found — rescan").
- `POST /scan` (admin) starts a rescan; `scanner::BackgroundScan` runs one scan at a time
  on a background thread.

### Changed

- `server.base_path` accepts only ASCII letters, digits, `-`, `.`, `_`, `~` and `/`.
- Authors with the same sort key are ordered by id, so author pages are stable.

## [0.2.0] - 2026-10-11

### Changed

- A new library (`.shelfgauge/`) is created only when PATH is given explicitly
  (`shelfgauge .`, `shelfgauge scan .`); without PATH, the current directory must
  already be a library, so `shelfgauge -v` in an arbitrary directory no longer creates
  `.shelfgauge/config.toml` there.

### Added

- Format-independent book model (`format::model`): `BookMetadata` (title, authors,
  series list with a verbatim index, genres, annotation, language, cover) and
  `BookContent` (bodies → section tree → blocks, images by id), with inline markup and
  links. Every block gets a deterministic `BlockId` (`b<n>`) in document order; the
  numbering rule is documented and pinned by a golden test. `PARSER_VERSION` = 1.
- `BookParser` trait and an extension → parser `Registry` (case-insensitive).
- FB2 encoding detection (`format::fb2::encoding`): BOM → UTF-16 pattern → XML
  declaration → valid UTF-8 → `chardetng` guess. Lying declarations are handled
  (declared UTF-8 but invalid → guessed; declared legacy but valid non-ASCII UTF-8 →
  UTF-8); mostly-valid UTF-8 with a few stray bytes stays UTF-8 (with replacement
  characters) instead of being misread as a legacy encoding; malformed input is reported
  instead of failing.
- FB2 parser (`format::fb2::Fb2Parser`, registered by `Registry::with_builtin_formats`):
  `<title-info>` metadata (title, authors, nested sequences, genres, annotation, language,
  cover) and full content (all bodies and FB2 block/inline elements, binaries with
  lenient base64 and MIME sniffing). Elements are matched by local name; unknown
  elements keep their text; trailing content after subsections is wrapped into an
  untitled section; a `<body>` image before the title is allowed. Never panics: non-XML/non-FB2 input, DTDs and nesting deeper than
  256 levels are errors; nesting beyond 64 levels is flattened to text.
- `format::PARSER_STACK_SIZE` (16 MB) and `run_with_parser_stack`: threads running
  parsers need this much stack.
- Container layer (`container`): `BookLocation` (path relative to the library root +
  optional zip entry identified by raw name bytes, index, size, CRC32) and `read_book`.
  Zip archives are listed from the central directory without decompression; entry
  display names are decoded as UTF-8, CP866, windows-1251 or CP437; directories,
  encrypted entries and nested archives are skipped. Reads check the recorded size and
  CRC32 (changed/missing entries report `needs_rescan`), stop at the declared size and
  refuse books over `ReadLimits::max_book_size` (256 MiB by default). Supported
  compression: stored, deflate, deflate64, bzip2, LZMA (all pure Rust).
- SQLite storage (`storage`, bundled SQLite via `rusqlite`): WAL mode (falls back to
  the rollback journal with a warning where WAL is unavailable), foreign keys, busy
  timeout; schema migrations via `PRAGMA user_version` (newer schemas are refused);
  read-only connection pool (`r2d2_sqlite`) for the web layer. Schema v1: containers
  (path, kind, size, mtime, content hash), books (location, metadata, cover MIME,
  status `ok`/`error`/`removed`), authors (de-duplicated by a normalized name key),
  series, genres and an FTS5 index (`unicode61`, prefix indexes, `ё` folded to `е`).
  Queries: idempotent book upsert, removal and relocation, matcher lookups by content
  hash and by entry size + CRC32, paged author list with prefix filter, books by
  author grouped by series, folder tree with zip archives as virtual folders, book
  details and full-text search with safe query building.
- Scanner (`scanner`) and `shelfgauge scan`: walks the library (symlinks not followed,
  `.shelfgauge/` and `[scan].exclude` gitignore patterns skipped, non-UTF-8 paths skipped
  with a warning), skips unchanged files and archives by `(size, mtime)`, lists changed
  archives from their central directory and re-parses only changed entries, parses in
  parallel (rayon, `PARSER_STACK_SIZE` stacks, panics caught per book) and writes
  through a single writer thread in batched transactions. Moved/renamed books keep
  their id: zip entries are matched by `(size, CRC32)` before decompression, plain
  files by an xxh3-128 content hash; ambiguous matches create new books. Crash- and
  error-resistant: archives are finalized only after all their books are written,
  unreadable directories/archives and transient read errors never remove books, a
  cancelled scan removes nothing. Progress counters and a summary (added, updated,
  moved, removed, unchanged, parsed, errors).
- Cover cache (`.shelfgauge/covers/<id>.<ext>`, atomic writes) and a parsed-content
  cache API (`.shelfgauge/content/`, postcard, keyed by content identity and
  `PARSER_VERSION`).

## [0.1.0] - 2026-10-11

### Added

- Library + binary crate layout (`src/lib.rs` engine with `#![warn(missing_docs)]`,
  thin `src/main.rs`).
- Base dependencies: `anyhow`, `thiserror`, `tracing`, `tracing-subscriber`, `clap`.
- Minimal CLI with `--version` and `--help`.
- `build.rs` version sync: the version from `Cargo.toml` is written into `README.md`
  and a missing `CHANGELOG.md` section header is added. The `+BUILD` counter is a local
  development aid: only debug builds show it in `--version`.
- `README.md` and `CHANGELOG.md`.
- GitHub Actions CI (fmt, clippy, test, doc) on Linux, Windows and macOS.
- Library root: positional `PATH` argument (default: the current directory); working
  data lives in `.shelfgauge/` inside it.
- Config file `.shelfgauge/config.toml` with `[server]`, `[scan]`, `[library]` and
  `[reader]` sections, created with commented defaults on first run. Missing keys use
  defaults, unknown keys are logged as warnings, invalid values fail with an error
  naming the key; `server.base_path` is normalized.
- CLI: `shelfgauge [PATH]` (serve), `shelfgauge scan [PATH]`, `--port`, `--bind`,
  `--no-scan` and `-v`/`-vv`; CLI values override the config file. Serve and scan are
  stubs that print the effective configuration.
- Logging to stderr via `tracing`; level from `-v` flags, else `RUST_LOG`.
