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

Your own name, color, PIN and passwords are on **My profile**, in the menu under your
picture; your row in the list is marked **You**.

## Admins and readers

An **admin** can change settings, rescan, manage profiles and see the Dashboard. A
**reader** reads and makes notes. There can be several admins, and there is always at least
one. What admins do with roles and profiles is listed in the **admin log** on the
Dashboard.

If no admin can get in any more, change a role at the computer:

```sh
shelfgauge profiles set-role Olga admin ~/Books
```

## PIN and passwords

There are three, for three different places. All are on **My profile**, under **Sign-in**:

| | PIN | Library password | Hub password |
|---|---|---|---|
| Asked | on the computer with the library, when choosing who is reading | when you open the library from [another device in your network](remote.md) | in the hub reader, on a phone or away from home |
| Form | 4 to 8 digits | at least 10 characters | at least 10 characters |
| Needed when | there is a second profile | you read over your own network | you read [through a hub](account.md) |

One that cannot be set now is still listed and says why:

- A **PIN** can be set once there is a second profile, and only at the computer with the
  library.
- The **hub password** and its **recovery code** can be changed there while that computer is
  [one of your devices](account.md#the-librarys-computer-as-your-device). You can always
  change them in the hub reader, under **My account**.

After five wrong tries of the PIN or the library password a profile is locked for 30 seconds,
then longer each time.

> A PIN keeps family members out of each other's profiles. It does not protect against
> someone with full access to the computer: they can read the library's files.

A forgotten PIN or library password can be removed by another admin in **Settings →
Profiles**, or at the computer: `shelfgauge profiles reset-pin NAME` removes the PIN,
`shelfgauge profiles set-password NAME` sets a new library password. For a forgotten hub
password see [Password and recovery code](account.md#password-and-recovery-code).

## Showing what you read

On **My profile**, **Show my reading to the other profiles** lets the others see which
books you are reading and how far you are. They see it on their Bookshelf, under **Family
is reading**. It is off until you turn it on, and never shows bookmarks, quotes or notes.

## Deleting a profile

**Settings → Profiles** → the profile → delete. Its places and notes go with it. Its
Markdown files in `.shelfgauge/annotations/` stay.
