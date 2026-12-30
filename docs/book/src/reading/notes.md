# Bookmarks, quotes and notes

| To keep | Do this | Listed under |
|---|---|---|
| a place | `b`, or the bookmark button | Bookmarks |
| a passage | select the text, choose **Quote** | Quotes |
| a passage with your thought | select the text, choose **Note** | Quotes |
| a thought about a place | `w`, or the pencil button | Bookmarks, under Notes |

On a phone, press a word long and choose **Quote** at the bottom of the screen. Then tap the
last word: the quote takes whole words, and more taps move its ends. You can scroll or swipe
to the next page in between. **Save** keeps the quote, **Note** adds your thought, **✕**
leaves without a quote. If you do not choose **Quote**, the selection is the browser's own,
with its menu.

Bookmarks and notes made with a key belong to the place at the top of the page.

Quotes are highlighted in the text. A selection has to lie within one part of the book. In
the note field, `Ctrl+Enter` saves and `Esc` cancels.

## Finding them again

They are in the reader's sidebar and on the book's page. Click one to go to its place.
On the book's page you can also change a note or delete an entry; the text of a quote stays
as it is in the book.

Bookmarks are listed in the order of the book. Each is named by its place and chapter, such
as *37% · Chapter I*.

The buttons above the list of quotes work on the ones you select: copy them, write a note
or delete them. Under **⋯**, **Export** takes them out as text.

## They stay with the book

Notes belong to the contents of a book, not to its file name, so they survive moving and
renaming. If you replace a book by a corrected edition, shelfgauge looks for each quote in
the new text and moves it there. A quote it cannot find is kept and marked *place not
found*.

If you remove a book from the library, its notes are kept for 30 days, or as many as you
[set](../reference/config.md#annotations).

## As Markdown files

shelfgauge keeps a Markdown file for each book you have notes in, in
`.shelfgauge/annotations/`: bookmarks, then quotes by chapter, with links back into the
reader. You can open the folder in any notes program.

The files only go one way. shelfgauge writes them again after each change, and changes you
make in them are lost. To write them all anew:

```sh
shelfgauge annotations export ~/Books
```

**Export annotations** on the Dashboard does the same.
