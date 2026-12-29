# What a hub sees

Without a hub, shelfgauge sends nothing to anyone. This chapter is about what changes when
you use one.

Books, notes and letters are encrypted before they leave your device or your library's
computer. The hub stores them without being able to open them.

| | The hub | Your library's admin |
|---|---|---|
| Titles and text of your books | no | yes, they are the library's |
| Notes, quotes and places you make on your own devices | no | no |
| Notes you make at the library's computer | no | whoever administers that computer can |
| Text of your letters | no | no |
| Your password | no | no |
| That you wrote to someone, and when | yes | no |
| The names of accounts and libraries | yes | those of their own library |
| Number and size of the books stored, and when you are online | yes | partly |
| A library's card | yes, it is public | yes |

**Another hub** gets something only if you turn to a library or a person there. It sees your
address, when you ask, write or read, and, when you read that library's catalog or books, your
IP address. The books, requests and letters are encrypted for it too.

## What the admin can do

They can reset your password and end your access to the books. A reset lets them into your
account, but not into notes and letters: those need a key that only your devices, your
password and your recovery code open. The exception is if you chose **Trust the code to the
library**.

## What you should know

- **The reader comes from the hub.** Its operator serves the program that opens your notes in
  the browser. An operator who changed it could read along. Use a hub run by someone you
  trust, or your own. Anyone can compare a hub's reader with the released one:

  ```sh
  shelfgauge hub check https://hub.shelfgauge.org
  ```

  This shows what the hub sends to you now, not what it sends to others.
- **Lost devices.** Remove a lost phone under **My account → Your devices** and set a new
  password.
- **Letters are kept by both sides.** Deleting one here does not delete the other person's
  copy.
- **A hub is not a backup.** It may delete books that nobody opened for a long time, and
  accounts nobody used.
