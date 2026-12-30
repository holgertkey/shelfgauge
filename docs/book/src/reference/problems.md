# Problems and answers

## Starting

**"The port is already in use."** Another program, or another shelfgauge, uses it. Stop it,
or choose another port with `--port 8743` or in the [settings](config.md#server).

**It says the folder is not a library.** You started it without naming a folder. Use
`shelfgauge ~/Books`, or `shelfgauge .` for the current one.

**It stops with a message about `config.toml`.** A value in the file is wrong; the message
names it. Correct it, or delete the line to use the default.

## Books

**A book is missing.** Rescan. If it is still not there, look at the list of books that could
not be read, on the Dashboard or with `shelfgauge errors`. Very short text files are skipped,
and HTML has to be [turned on](../start/formats.md#html).

**A book is there twice.** There are two files. **Duplicates** in the statistics shows where
they are.

**A book has a wrong title or author.** shelfgauge shows what the file says. Correct the file
with a program such as Calibre and rescan.

**A book is marked DRM.** It is protected and opens only in the shop's own app.

**The first scan takes long.** It reads every book once. You can read meanwhile, and later
scans look only at what changed.

## Other devices

**The page does not open on my phone.** shelfgauge answers only its own computer until you
[change that](../family/remote.md), or use a [hub](../family/hub.md).

**"Forbidden: unknown Host header".** You open the library under a name it does not know. Add
the name on **Settings → Server**, under other names of this computer.

**shelfgauge does not start after I turned on logins.** An admin must have a library password first:
`shelfgauge profiles set-password NAME ~/Books`.

**My profile says "On this computer only".** It has no library password. Set one on **My
profile** at the computer.

## Through a hub

**A book I asked for does not come.** The library's computer is probably off. The request
waits, and Explore says when the computer is usually on.

**My phone is signed out by itself.** On an iPhone or iPad, add the reader to the home screen;
otherwise Safari clears it after a week without a visit. Sign in again: your notes are safe.

**A link opens inside a messenger and cannot be saved.** Open it in the phone's browser, from
the messenger's menu.

**"The library's quota is used up".** Your library has used its space on the hub.
**Dashboard → Hub** shows how much. Take books off with **Delete for everyone**, or ask the
hub's operator for more.

**"The hub is full".** The hub itself has no room left, for any library. Only its operator can
change that. Try again later, or tell them.

**The library says the hub is too old.** The hub must be updated first. Ask its operator.

**I forgot my hub password.** See [Password and recovery
code](../family/account.md#password-and-recovery-code).

## Getting help

Look through the [open problems](https://github.com/holgertkey/shelfgauge/issues), or write a
new one with the version (`shelfgauge --version`), your system and what you did. Do not post
recovery codes, invite links or your `.shelfgauge` folder.
