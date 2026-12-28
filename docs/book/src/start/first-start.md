# The first start

Open a terminal and give shelfgauge the folder with your books:

```sh
shelfgauge ~/Books
```

It prints an address, by default `http://127.0.0.1:8742/`. Open it in a browser on the
same computer.

The first scan starts at once, in the background. Books appear as they are found, and you
can already open them. A few thousand books take minutes; the message at the top of the
page shows how far it is.

## Open a book

1. A new library opens on **Explore**. **Recently added** shows the newest books.
2. Pick one, or find another in the list on the left, by **Authors** or **Folders**.
3. The book's page shows the cover, series, genres and description. Press **Read**.

When you come back, the book is on the **Bookshelf**, which is the first page from now on,
under **Currently reading**. **Continue** takes you to where you stopped.

## Next steps

At the end of **Explore** an admin finds **Next steps**: what to set up for reading on a
phone and for keeping your notes safe, with a mark at each step that is done. Reading on
this computer needs none of them. Fold the list when you do not need it; it stays there.

## Stop and start again

Press `Ctrl+C` in the terminal to stop. Start it again with the same command; the library
is there at once, and only new and changed files are read.

If a scan is stopped halfway, the books found so far stay, and the next scan does the
rest.

## What is in the folder now

shelfgauge made a folder `.shelfgauge` inside your books folder:

| Inside `.shelfgauge` | What it is |
|---|---|
| `config.toml` | the [settings](../reference/config.md) |
| `userdata.sqlite` | profiles, places, bookmarks, quotes and notes |
| `annotations/` | your bookmarks and quotes as Markdown files |
| the rest | the index, covers and other data that can be made again |

Because all of it is inside the folder, you can move the folder or the whole disk to
another computer and go on there.

`userdata.sqlite` is the one thing a new scan cannot bring back.
See [Copies and recovery](../safety/copies.md).

> A new library is made only when you name the folder. `shelfgauge` without a folder works
> only inside a folder that is a library already. To make one of the current folder, use
> `shelfgauge .`

## New, moved and deleted books

Add books to the folder at any time and press **Rescan the library** (the round arrow in
the top bar). A book you moved or renamed is recognized by its contents and keeps your
place and notes. Notes of a book you removed are kept for 30 days in case it comes back.

shelfgauge also looks for changes at every start. To skip that, use `--no-scan`.
