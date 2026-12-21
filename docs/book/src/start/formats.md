# Book formats

shelfgauge reads FB2, EPUB, plain text and, if you turn it on, HTML. Books may also be in
`.zip` archives, one or many per archive; an archive is shown like a folder.

PDF, MOBI, AZW and DjVu are not supported.

## FB2

FictionBook 2 in any usual encoding, also zipped as `.fbz` or `.fb2.zip`. Files with
broken markup are repaired while reading where possible.

## EPUB

EPUB 2 and 3. The contents, footnotes and links work. shelfgauge shows the text in its own
typography: the book's fonts, styles and scripts are not used.

## Plain text

`.txt` files in UTF-8, UTF-16 or an older code page such as windows-1251, KOI8-R or CP866;
the encoding is recognized. Paragraphs are found in the three common ways of laying out a
text file, and lines such as `CHAPTER IV` or `Глава 1` become chapters. A file named
`Author - Title.txt` gives the author and the title.

Short files (under 2,000 characters) and files named like `readme.txt` are not taken for
books.

## HTML

Off by default, because most HTML files in a folder are not books. If yours are, turn it on
in **Settings**, under what to scan, or add `"html"` to `scan.formats` in the
[settings file](../reference/config.md), and rescan. Pages with very little text, or mostly
links, are skipped. Pictures in HTML books are not shown yet.

## Protected books

Books with DRM (Adobe, Readium LCP, Apple) are listed with their description and marked
**DRM**, but cannot be opened. Read them in the app of the shop they came from.

## Books that could not be read

They are counted on the **Dashboard** with a link to the list, which gives the path and
the reason for each. The same list in the terminal:

```sh
shelfgauge errors ~/Books
```

Fix or replace the files and rescan.
