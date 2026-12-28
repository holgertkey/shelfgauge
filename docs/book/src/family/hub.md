# Putting the library on a hub

shelfgauge works on one computer without anything else. A **hub** adds what one computer
cannot do: read on a phone away from home and while the computer is off, give books to
people who live elsewhere, and write to them.

A hub is a server that keeps encrypted copies of the books you send it, and of notes and
places. It cannot read any of it: the keys are only on your library's computer and on the
devices of your people. What it does see is in [What a hub sees](../safety/privacy.md).

## Which hub

- **Someone's hub.** You need its address, such as `https://hub.shelfgauge.org`, and often an
  invite code from the person who runs it. Look at its terms: they say how much you may
  store and how long books stay.
- **Your own hub.** The same program runs it: `shelfgauge hub`. It needs a server with a
  public name and HTTPS. The [guide for hub
  operators](https://github.com/holgertkey/shelfgauge/blob/main/docs/HUB.md) starts with a
  trial from your own computer and goes on to a server.

## Putting the library on it

This is done at the computer with the library, by an admin.

![Settings → Hub](../images/hub-settings.png)

1. Open **Settings → Hub**, enter the hub's **Address** and press **Save**.
2. Choose the library's **handle**: 3 to 32 Latin letters, digits, dashes or underscores,
   for example `smiths`. It ends the address of everyone in the library, as in
   `olga.smiths`.
3. **This computer is my device**, ticked by default, makes your own account at once. Give
   your name: with the handle it is your address. The box also puts your personal key on
   this computer, so notes made here reach your phone. Leave it unticked if other people
   administer this computer, since they could read those notes.
4. Enter the **invite code** if the hub asks for one, and press **Put the library on the
   hub**. This may take a few seconds or, on a busy hub, longer; the page shows how it goes.

No password is asked: this computer is your first device, and your phone is paired from it.
But if you lose all your devices, only a password or a code opens your notes again. So if
you ticked the box, do two things now on **My profile**, under **Sign-in**:

- set your **Hub password**, to sign in on any device;
- press **Make my recovery code** and keep the code. It brings your notes back even if you
  forget the password. It is shown only once.

> Handles and names are chosen for good. A handle can be corrected only until the library
> is first used, that is until someone signs in on a device or a book is sent.

Nothing has left your computer yet. A book goes to the hub only when you send it, or when
a member asks for one from a folder you show them.

Next: [Reading on a phone](phone.md). A hub may delete a library that nobody uses in its
first days, so pair your phone or send a book soon.

## After that

**Next steps**, at the end of **Explore**, shows what is done and what is not yet.

- **Make the library's recovery code** in **Settings → Hub**, and store it away from this
  computer. It is not your own code: it brings back the library's place on the hub, not
  your notes. See [Copies and recovery](../safety/copies.md).
- **On the devices** sets how the library appears on phones, whether members see that this
  computer is online, and how large pictures in books may be.
- A new library may be on probation for a while, with less room and fewer invites.
  **Dashboard → Hub** shows until when.

## Leaving the hub

**Settings → Hub → Delete the library on this hub** removes it there: all its accounts,
books and letters. Books and notes on your computer stay. To change to another hub, delete
the library on the first one; everyone is then invited again.
