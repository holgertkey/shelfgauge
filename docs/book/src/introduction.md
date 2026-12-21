# Introduction

shelfgauge turns a folder of ebooks into a library you open in the browser. Point it at
the folder; it finds the books, also inside `.zip` archives, and shows them by author,
folder, series and genre. You read them in the same browser window, and it remembers
your place, your bookmarks and your quotes.

![The library in the browser](images/library.png)

It is one program with no other parts to install. It runs on your own computer and,
unless you choose otherwise, talks to nobody.

- **Your books are never changed.** shelfgauge only reads them. Everything it makes
  itself is in one folder, `.shelfgauge`, next to the books.
- **Several people can share a library**, each with their own places, notes and themes.
- **You can read on a phone**, also when the computer is off, through a *hub*: a server
  that keeps encrypted copies it cannot read.
- **On a hub, people can write to each other** and libraries can open their catalogs to
  one another, if they want to.

## How this guide is arranged

Start with [Installation](start/install.md) and [The first start](start/first-start.md);
ten minutes are enough to be reading. The next parts can be read in any order, when you
need them:

| You want to | Read |
|---|---|
| find your way in the library and in a book | [Finding books](reading/library.md), [The reader](reading/reader.md) |
| share the computer with your family | [Profiles](family/profiles.md) |
| read on a phone | [Putting the library on a hub](family/hub.md), [Reading on a phone](family/phone.md) |
| give books to someone far away | [Inviting people](family/invite.md) |
| write to people, read other libraries | [Mail](people/mail.md), [Other libraries](people/libraries.md) |
| be sure nothing gets lost | [Copies and recovery](safety/copies.md) |
| look up a command or a setting | the [Appendix](reference/commands.md) |

## Words used here

- **Library**: a folder with books that shelfgauge serves.
- **Profile**: one person's place in a library.
- **Admin**: a profile that may change settings and manage the other profiles. The
  others are **readers**.
- **Hub**: a server that passes books, notes and letters between a library and the
  devices of its people. Everything on it is encrypted.
- **Member**: a person of a library who has an account on its hub.
- **Hub reader**: the reading app that a hub serves to phones and other browsers.

shelfgauge is at an early stage (version 0.x): settings and addresses may still change
between versions. The
[changelog](https://github.com/holgertkey/shelfgauge/blob/main/CHANGELOG.md) lists what
changed.
