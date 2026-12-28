# Commands

`PATH` is the folder with the books. Without it, the current folder is used, if it is a
library. `shelfgauge COMMAND --help` explains each command.

## Serving a library

```text
shelfgauge [OPTIONS] [PATH]
```

| Option | Meaning |
|---|---|
| `--port PORT` | the port to use instead of `server.port` |
| `--bind ADDRESS` | the address to listen on instead of `server.bind` |
| `--no-scan` | do not look for changed books at the start |
| `-v`, `--verbose` | log more |
| `-vv`, `--trace` | log everything, with the time each step took |
| `--log-format json` | log one JSON object per line |
| `-V`, `--version` | print the version |

## The index

| Command | What it does |
|---|---|
| `shelfgauge scan [PATH]` | look for new, changed and removed books, and stop |
| `shelfgauge errors [PATH]` | list the books that could not be read, with the reason |

## Profiles

| Command | What it does |
|---|---|
| `shelfgauge profiles list [PATH]` | list the profiles with their roles |
| `shelfgauge profiles add NAME [PATH] [--admin]` | add a profile |
| `shelfgauge profiles remove NAME [PATH] [--yes]` | delete a profile with its notes; `--yes` does not ask |
| `shelfgauge profiles set-role NAME admin\|reader [PATH]` | change a role |
| `shelfgauge profiles reset-pin NAME [PATH]` | remove a forgotten PIN |
| `shelfgauge profiles set-password NAME [PATH]` | set the library password, for other devices |
| `shelfgauge profiles remove-password NAME [PATH]` | remove it |
| `shelfgauge profiles log [PATH]` | what the admins did in the last year |
| `shelfgauge profiles restore-backup NAME [PATH]` | put a member's sealed notes back on the hub, if the hub lost them |

## Copies

| Command | What it does |
|---|---|
| `shelfgauge copy [PATH] [--to FILE]` | make a [copy of the library](../safety/copies.md) |
| `shelfgauge copy --check FILE` | list what a copy holds |
| `shelfgauge annotations export [PATH] [--profile NAME]` | write the Markdown files of all notes, or of one profile's, anew |

## Recovery

For a library on a hub; see [Copies and recovery](../safety/copies.md#the-librarys-recovery-code).

| Command | What it does |
|---|---|
| `shelfgauge recovery code [PATH]` | make the library's recovery code; an older one stops working |
| `shelfgauge recovery status [PATH]` | whether there is a code, and whether a restore was started with it |
| `shelfgauge recovery cancel [PATH]` | cancel such a restore |
| `shelfgauge recovery restore HUB HANDLE [PATH]` | restore a lost library; run it again after the hub's delay |
| `shelfgauge recovery forget [PATH]` | forget a restore that waits here |

## Running a hub

`shelfgauge hub` and its commands are described in the [guide for hub
operators](https://github.com/holgertkey/shelfgauge/blob/main/docs/HUB.md). One is useful to
everyone: `shelfgauge hub check URL` tells whether a hub serves the unchanged reader.
