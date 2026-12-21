# Profiles

A profile is one person's place in the library. Each has their own reading places,
bookmarks, quotes, notes, themes and reading settings. The books and the library's
settings are shared.

With one profile you notice nothing of this. As soon as there is a second one, each
browser asks **Who is reading?** and remembers the answer until you choose **Switch
profile** in the menu under your picture.

## Adding someone

![Settings → Profiles](../images/profiles.png)

**Settings → Profiles** has two parts, for two kinds of people:

- **On this computer**: people who read here. Choose **Add a profile**, give a name and a
  color.
- **Through the hub**: people who read only on their own phone or computer, at home or far
  away. See [Inviting people](invite.md).

## Admins and readers

An **admin** can change settings, rescan, manage profiles and see the Dashboard. A
**reader** reads and makes notes. There can be several admins, and there is always at least
one. What admins do with roles and profiles is listed in the **admin log** on the
Dashboard.

If no admin can get in any more, change a role at the computer:

```sh
shelfgauge profiles set-role Olga admin ~/Books
```

## PIN and password

They are for different places:

| | PIN | Password |
|---|---|---|
| Asked | on the computer with the library | on [other devices in your network](remote.md) |
| Form | 4 to 8 digits | at least 10 characters |
| Set on | **My profile** → PIN | **My profile** → Password |

After five wrong tries a profile is locked for 30 seconds, then longer each time.

> A PIN keeps family members out of each other's profiles. It does not protect against
> someone with full access to the computer: they can read the library's files.

A forgotten PIN or password can be removed by another admin in **Settings → Profiles**, or
at the computer with `shelfgauge profiles reset-pin NAME` and `shelfgauge profiles
set-password NAME`.

The password for reading through a hub is a third thing: it belongs to your
[hub account](account.md).

## Showing what you read

On **My profile**, **Show my reading to the other profiles** lets the others see which
books you are reading and how far you are. They see it on their Bookshelf, under **Family
is reading**. It is off until you turn it on, and never shows bookmarks, quotes or notes.

## Deleting a profile

**Settings → Profiles** → the profile → delete. Its places and notes go with it. Its
Markdown files in `.shelfgauge/annotations/` stay.
