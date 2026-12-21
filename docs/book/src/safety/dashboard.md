# The Dashboard

The third tab, for admins. Settings change how the library works; the Dashboard shows how it
is doing.

![The Dashboard](../images/dashboard.png)

**Needs attention** lists what waits for you: requests and letters from other libraries,
messages of the hub's operator, books that could not be read and identical copies. Each line
leads to its page. The number on the tab counts requests and letters without an answer.

Below are the state of the library, its hub, its people and the other libraries, each with a
link to more.

## Maintenance

| Action | When you need it |
|---|---|
| **Rescan** | You added, changed or moved books. |
| **Re-read all books** | A new version of shelfgauge reads some books better, or covers and descriptions look wrong. Takes long in a big library. |
| **Clear the content cache** | Opened books look damaged, or you want the space back. |
| **Export annotations** | You want the Markdown files of all notes written anew. |
| **Make a copy of the library** | Regularly. See [Copies and recovery](copies.md). |

**Recent actions** is the admin log: role changes, deleted profiles, recovery codes, and who
made this computer their device. It goes back a year. In the terminal:

```sh
shelfgauge profiles log ~/Books
```
