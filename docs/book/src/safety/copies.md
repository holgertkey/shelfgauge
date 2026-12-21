# Copies and recovery

Your books are ordinary files: back them up as you do your other files. This chapter is
about what shelfgauge adds, which is notes, reading places, profiles and the library's keys.

## Which one helps when

| What happened | What brings it back |
|---|---|
| The disk or the folder is lost, and you have a copy | the copy: everything in it |
| The folder is lost, no copy, the library was on a hub | the **library's recovery code**: its place on the hub, members and keys |
| You forgot your hub password | your **own recovery code**: your account and your notes |

The two codes are different things, and neither replaces a copy.

## A copy of the library

On **Settings → Server** press **Make a copy of the library**, or:

```sh
shelfgauge copy ~/Books
```

This writes one `.zip` beside the library's folder, also while shelfgauge runs. It holds
profiles, notes, places, settings and the hub's data, but not the books and not what can be
made again. To choose the file, and to see what is in one:

```sh
shelfgauge copy ~/Books --to /media/usb/books-copy.zip
shelfgauge copy --check /media/usb/books-copy.zip
```

> The copy is not encrypted. With it someone can act as your library and read notes made at
> this computer. Keep it as safe as the library itself, and not on the same disk.

### Restoring it

1. Put the books back in a folder.
2. Unpack the `.zip` into that folder, so that it contains `.shelfgauge`.
3. Start `shelfgauge` with the folder.

Do not run the old and the restored library at the same time if it is on a hub.

## The library's recovery code

For a library on a hub. An admin makes it on **Settings → Hub → The library's recovery
code**. It is shown once: print it or save it, away from this computer.

To restore the library on another computer:

1. Put the books in a folder and start shelfgauge with it, as a new library.
2. Open **Settings → Hub → Restore a library from its recovery code** and enter the hub's
   address, the library's handle and the code.
3. The hub waits before it hands the library over, usually 72 hours. If the old library
   still runs, it shows a warning during this time and can cancel. This protects you if
   someone finds the code.
4. Come back when the time has passed and enter the code again.

Members, their accounts, the keys and the books on the hub are back as they were. Notes that
were kept only on the lost computer are not, nor are PINs and settings. The same can be done
in the terminal with [`shelfgauge recovery`](../reference/commands.md#recovery).

## Your own recovery code

Everyone with a hub account has one. See [Your hub
account](../family/account.md#password-and-recovery-code).

## A good routine

- Make a copy after big changes, and every month or so.
- Keep one copy outside the house or on another machine.
- Make the library's recovery code the day you put it on a hub.
- Ask your people whether they have kept theirs.
