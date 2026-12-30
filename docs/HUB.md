# Deploying a hub

A hub (`shelfgauge hub`) keeps encrypted copies of books and reading data for the
phones of one or more libraries; how a library and its people use one is in the
[User Guide](https://shelfgauge.org/guide/family/hub.html). This guide is for
the person who runs it. It starts with putting a hub on the internet: first on
your own computer through ngrok, to read on a real phone, then on a server with
Caddy, by hand or with one script ("Automatic setup"). The files it uses are in
[`deploy/hub/`](../deploy/hub/):

- [`Caddyfile`](../deploy/hub/Caddyfile): Caddy in front of the hub, with HTTPS;
- [`shelfgauge-hub.service`](../deploy/hub/shelfgauge-hub.service): the systemd unit;
- [`hub.toml.example`](../deploy/hub/hub.toml.example): the settings of a hub on the
  internet (a library's `max_bytes` holds its books, records and catalog; since 0.25
  a library uploads the Explore thumbnails ahead, up to 5 % of it);
- [`setup.sh`](../deploy/hub/setup.sh) with
  [`setup.env.example`](../deploy/hub/setup.env.example): the whole server in one
  script; [`update.sh`](../deploy/hub/update.sh): installing a release;
  [`push-staging.sh`](../deploy/hub/push-staging.sh): a build of your own on a staging
  hub; the staging hub's unit, Caddy site and settings (`*staging*`); the site check
  and the backups (`shelfgauge-hub-watch*`, `shelfgauge-hub-backup*`, `backup-pull/`).

The hub listens on `127.0.0.1:8743` and has no TLS of its own. Phones need HTTPS (the
reader's encryption and offline storage work only there), so something in front of
the hub ends TLS and passes requests on: ngrok for a test, Caddy on a server. Both run
on the hub's machine, which is what the hub expects by default:

- **`[server] allowed_hosts`** must name the public host name: the hub answers only
  to the names it knows (protection against DNS rebinding). Without it every request
  through the proxy gets `403 Forbidden: unknown Host header`, and the hub says so at
  start and in its log.
- **`[server] trusted_proxies`** is `["127.0.0.1", "::1"]` by default: Caddy and
  ngrok name the client in `X-Forwarded-For`, so each client has its own budget for
  signing in and invites. A hub created before this default has `trusted_proxies = []`
  in its `hub.toml`, which means "trust no proxy" (all clients then share one budget):
  delete that line.

## Trying it from a phone with ngrok

[ngrok](https://ngrok.com/) gives your computer a public HTTPS address without a
server, a domain or open ports. Its free plan is enough to try a hub with a few
books.

1. **Install the ngrok agent** and connect it to your account
   (`ngrok config add-authtoken <token>`, from the ngrok dashboard). The dashboard's
   **Domains** page shows your free dev domain, e.g. `your-name.ngrok-free.dev` (older
   accounts have `.ngrok-free.app`). It stays the same for your account, which
   matters: a library cannot move to another hub address while it is on a hub.

2. **Create the hub** and stop it (Ctrl+C) once it says it is serving:

   ```sh
   shelfgauge hub --data ~/shelfgauge-hub
   ```

3. **Name the domain** in `~/shelfgauge-hub/hub.toml`, in the `[server]` section:

   ```toml
   allowed_hosts = ["your-name.ngrok-free.dev"]
   ```

4. **Start the hub and ngrok**, each in its own terminal:

   ```sh
   shelfgauge hub --data ~/shelfgauge-hub
   ngrok http 8743 --url https://your-name.ngrok-free.dev
   ```

   ngrok passes the `Host` header on unchanged, so the hub sees its public name, and
   appends the client's address to `X-Forwarded-For`.

5. **Put the library on the hub**: `shelfgauge hub invite --data ~/shelfgauge-hub`
   prints an invite code. In the library, **Settings → Hub**: hub address
   `https://your-name.ngrok-free.dev`, save (no restart); then **Put the library on the
   hub** on the same page with the code.

6. **On the phone**: **Read on phone** on a book card shows a QR code; scanned with
   your phone, it opens the book and signs the phone in. **Settings → Profiles →
   Invite someone** does the same for another person.

The hub and ngrok must run while phones fetch books and sync; a book once opened stays
readable on the phone without them.

**Free plan limits** (from ngrok's documentation; check the current ones there):

- Before HTML pages, ngrok shows a warning page; **Visit** on it sets a cookie that
  lifts it for 7 days. The library's requests and the reader's calls to the hub are
  not affected (the reader sends ngrok's `ngrok-skip-browser-warning` header).
  Because of this page, Chrome cannot install the reader as an app behind a free
  ngrok domain (it fetches the app manifest without the cookie); reading in the
  browser works.
- A phone updates its reader (after the hub is updated, or the first time after
  shelfgauge 0.22.0) only with that cookie, since the browser fetches the new version
  without the reader's header. When **My account** shows the hub's version as unknown,
  or a new hub version does not arrive, open `https://your-name.ngrok-free.dev/terms`
  on the phone (a page the reader does not keep offline), press **Visit**, then open
  the shelf again.
- 1 GB of traffic and 20 000 HTTP requests a month; illustrated books use the
  traffic up fast.

**Trying the Caddyfile on the laptop** (optional; [Caddy](https://caddyserver.com/docs/install)
installed): with the hub running, start Caddy on plain HTTP and point ngrok at it.
The hub's settings stay the same. In this chain Caddy does not trust the ngrok agent
and replaces its `X-Forwarded-For` with `127.0.0.1`, so all clients share one budget;
it is only for trying the file:

```sh
SHELFGAUGE_HUB_DOMAIN=:8080 caddy run --config deploy/hub/Caddyfile
ngrok http 8080 --url https://your-name.ngrok-free.dev
```

## On a server

A small VPS with local SSD and traffic included is enough (a plain-text book is
0.1–1.5 MB encrypted, an illustrated one tens of MB). The commands are for Debian or
Ubuntu, as root.

These are the steps by hand; "Automatic setup" below does them with one script.

1. **DNS**: an `A` (and `AAAA`, if the server has IPv6) record of your name, e.g.
   `hub.example.org`, pointing to the server.

2. **Firewall**: only SSH, HTTP and HTTPS (`ufw allow 22,80,443/tcp && ufw enable`).
   Port 80 is needed for the certificate and the redirect to HTTPS; 8743 stays closed.

3. **The program and its user**: copy the `shelfgauge` binary of a
   [release](https://github.com/holgertkey/shelfgauge/releases) to
   `/usr/local/bin/shelfgauge-hub` (the unit starts that name) and link the usual name
   to it (`ln -s shelfgauge-hub /usr/local/bin/shelfgauge`), then

   ```sh
   useradd --system --home-dir /srv/shelfgauge-hub --shell /usr/sbin/nologin shelfgauge
   mkdir -p /srv/shelfgauge-hub
   cp hub.toml.example /srv/shelfgauge-hub/hub.toml   # from deploy/hub/
   chown -R shelfgauge: /srv/shelfgauge-hub
   ```

   Edit `/srv/shelfgauge-hub/hub.toml` (the example lists every setting with its
   default; an unknown key is an error): the lines marked `CHANGE` (`allowed_hosts`
   with your name, `[operator]`; `max_total_bytes` and `max_held_calls` are `"auto"`), and
   `registration` (`"invite"` for people you know, `"open"` for anyone, see
   "Registration and probation"). Write the
   terms of use to `/srv/shelfgauge-hub/terms.txt` if the hub is open to people you do
   not know (see "Terms of use" below).

4. **The service**: copy `shelfgauge-hub.service` to `/etc/systemd/system/`, then
   `systemctl daemon-reload && systemctl enable --now shelfgauge-hub`. The log is in
   `journalctl -u shelfgauge-hub` (JSON lines; no client addresses, no secrets).

5. **Caddy**: install it from its
   [Debian/Ubuntu repository](https://caddyserver.com/docs/install#debian-ubuntu-raspbian),
   copy `deploy/hub/Caddyfile` to `/etc/caddy/Caddyfile` and give it the domain:
   either replace `{$SHELFGAUGE_HUB_DOMAIN}` in the file with it, or set the variable
   for the service with `systemctl edit caddy`:

   ```ini
   [Service]
   Environment=SHELFGAUGE_HUB_DOMAIN=hub.example.org
   ```

   then `systemctl restart caddy`. Caddy gets and renews the certificate itself and
   writes no access log (the file has no `log` directive).

6. **Check it**: `shelfgauge hub check https://hub.example.org` (from any computer)
   compares the reader app the hub serves with the copy in your program, and
   `curl https://hub.example.org/api/info` answers with the hub's version.
   `sudo -u shelfgauge shelfgauge hub invite --data /srv/shelfgauge-hub` gives a
   library its invite code (run hub commands as the hub's user, so the files they
   write stay its own).

**Moving from the ngrok test to the server**: a library cannot change its hub while it
is on one. On **Settings → Hub**, first **delete the library on this hub** (the test
hub), then enter the new address, save and put the library on the new hub; every
member gets a new invite.

**Backups**: the database first, then the blobs (a blob without a database row is
harmless, the reverse is a broken book):

```sh
sqlite3 /srv/shelfgauge-hub/hub.sqlite ".backup /backup/hub.sqlite"
rsync -a /srv/shelfgauge-hub/blobs/ /backup/blobs/
```

(or Litestream for the database and the same `rsync`). To restore, put both, with
`hub.toml` and `terms.txt`, into a data directory and start the hub.

**Watching it**: `shelfgauge hub status` on the server, an external check of
`GET https://hub.example.org/api/info` (it says `"accepting": false` when
`max_total_bytes` is reached), disk space, and `journalctl -u shelfgauge-hub`
("Operating a hub" and "Checks" below).

**Expiry and takedowns**: `publication_expiry_days` frees the hub's disk by deleting
its copy of a book nobody opened for that many days; the phones that have the book
keep theirs and read it offline as long as it is on their Bookshelf. A phone without
a copy asks the book's library for it when the book is opened, and the library sends
it again (a new copy on the hub) the next time its computer is on.
`shelfgauge hub takedown <publication-id>` deletes the hub's copy too, and a phone that
has one deletes it the next time it opens the book with a connection.

**Keeping books only until delivered (a mailbox)**: with a small
`publication_expiry_days` (3, say) the hub keeps the libraries' catalogs, shelves,
marks and positions, but a book only for the few days its readers need to download
it (the first open on a device downloads the whole book). Far less disk, and far
fewer books stored on your server. The cost: a book sent to a phone and not opened
within those days, or opened on a new device later, comes only once its library's
computer is on again. The reader shows the number of days (from `/api/info`). The
default, 0, keeps books until their library deletes them.

**Deleted and expiring accounts**: when a library's admin deletes a member, the hub
keeps the account for `[libraries] deletion_delay_days` (14), read only: the person
signs in, reads and exports their personal data, and every device of theirs shows the
date; the admin can cancel meanwhile. The daily expiry run deletes it at its date
(0 deletes at once). With `expiry_days` set, the admin sees a member's expiry date from
`expiry_warning_days` (30) ahead. Leaving the library is always at once. Accounts the
operator deletes (`hub account … delete`) do not wait.

**What a person gets back** (V3, tell your users): their notes, quotes, bookmarks and
places are sealed under a key only their devices hold, so the hub, its operator and
the library's admin cannot restore them by themselves.

| Lost | Restored from |
|---|---|
| the password | another signed-in device (it asks for a new password after the admin's reset link), or the recovery code (Sign in → Forgot your password) |
| the password and every device | the recovery code: one's own, or the copy trusted to the library (its reset link then brings the notes) |
| the data on the hub | the library's sealed backup (`shelfgauge profiles restore-backup <name>`), or the devices |
| all of it, with no code | the notes are lost; the account and the books stay |

**What a library gets back** (V3 Phase 48.1): a library makes its own recovery code
on Settings → Hub (or `shelfgauge recovery code`), apart from anyone's personal
code. Its vault, sealed under that
code, waits on the hub and follows the library's changes. A restore from the code goes
into a fresh library and is handed out only after `[libraries] recovery_delay_hours`
(72; 0 = at once), which the library holding the current token sees on every admin
page and can cancel. The operator has no command to give a library a new token or
move its handle: the hub cannot tell an owner from someone who wants the handle.

| Lost | Restored from |
|---|---|
| the library's folder, with a copy | the copy: everything, local profiles included |
| the folder, no copy, with the library's code | the code: the library on the hub with its id, handle, keys, members and grants; profiles without PINs and passwords; nobody's notes on the computer: each person who wants it as their device signs in on it again |
| the folder, no copy, no code | the library on the hub is lost: the operator deletes it (`hub delete-library`), a new registration under another handle (the old one is held, see "Addresses are permanent"), invites again; the members move their notes by Export and Import |

**Owner accounts (0.28)**: libraries of 0.27 have an owner account that the
library's own token reads and writes. A 0.28 library pairs its computer as a device
of that account at its first sync and asks the hub to make it an ordinary account
(`POST /api/library/owner/release`); new libraries get none (`first_device` at the
registration). A 0.28 hub keeps the `owner/*` routes and the owner rule for one
release, for the libraries not updated yet: update the hub first.

**Updates**: replace the binary and `systemctl restart shelfgauge-hub`; the database
migrates itself. The
migrations go forward only: copy the database first
(`sqlite3 hub.sqlite ".backup hub-before.sqlite"`), so an older version can be put
back. `update.sh` (below) does all of it, except the one step below.

**From 0.28 to 0.29**: `update.sh` is enough; your `hub.toml` needs no change. A hub with
exactly one name in `allowed_hosts` and no `base_path` exchanges requests and letters with
other hubs from the first start on: add `[network] exchange = "off"` before the update if
you do not want that, or `"listed"` to name the hubs yourself ("Other hubs" below). The
server then needs outgoing HTTPS, and your terms of use should say what other hubs learn.

**From 0.26 or 0.27 to 0.28**: `update.sh` changes the binary, not the systemd units.
The new units set `LimitNOFILE=65536` (every held call is an open connection): copy
`deploy/hub/shelfgauge-hub.service` to `/etc/systemd/system/` (compare it with yours
first), then `systemctl daemon-reload` and `systemctl restart shelfgauge-hub`. Without
it the hub works as before and `hub status` warns when the limit is too low for
`max_held_calls`. Your `hub.toml` needs no change: the new keys have defaults, and
sharing books between libraries stays off until `[lending] outsiders = true`.

**From 0.25 or older to 0.26** (the network of libraries): there is no migration. A
hub of 0.26 starts with an empty data directory and refuses an older hub's database,
so `update.sh` alone fails and puts the old version back. Libraries of 0.25 and 0.26
do not work with each other: tell the libraries' admins first (each one's last sync
of 0.25 brings its members' marks home; **Delete the library on the hub** then clears
it from the old hub), and update the hub before them. Then, as root:

```sh
# The 0.26 binary must accept the old settings: unknown keys are now errors.
/path/to/0.26/shelfgauge hub check --data /srv/shelfgauge-hub   # without a URL: the file
systemctl stop shelfgauge-hub
mv /srv/shelfgauge-hub /srv/shelfgauge-hub.v2-$(date +%F)        # kept as the backup
install -d -m 0750 -o shelfgauge -g shelfgauge /srv/shelfgauge-hub
cp -p /srv/shelfgauge-hub.v2-*/hub.toml /srv/shelfgauge-hub.v2-*/terms.txt /srv/shelfgauge-hub/
shelfgauge-hub-update v0.26.0 production
```

Fix `hub.toml` by the example ([`hub.toml.example`](../deploy/hub/hub.toml.example)
lists every setting) before stopping the hub if the check fails. The libraries then
update, register again and invite their members again; the phones sign in again.
Delete the old folder once the new hub runs well (the backups keep it as long as
their retention).

## Automatic setup

[`setup.sh`](../deploy/hub/setup.sh) sets up a fresh Debian 13 server (a plain image,
no control panel: it would take ports 80 and 443) with everything of "On a server",
and can be run again at any time: a second run changes nothing, and it never
overwrites a hub's `hub.toml` or data. Debian 13, since the release binary needs
glibc 2.39 or close (Debian 12 has 2.36).

```sh
tar -C deploy/hub -c . | ssh root@server 'mkdir -p shelfgauge-setup && tar -C shelfgauge-setup -x'
ssh root@server 'cd shelfgauge-setup && cp setup.env.example setup.env && nano setup.env'
ssh root@server shelfgauge-setup/setup.sh --check              # what it would change
ssh root@server shelfgauge-setup/setup.sh --version v0.24.0    # set up, install a release
```

`setup.env` holds your values: the hub's name and the staging hub's
(`STAGING_DOMAIN`, empty for none), the operator, the admin login and its key, the
deploy keys, the backup and the check. What the script does:

- packages, with Caddy and `gh` from their own apt repositories (their signing keys
  checked against fingerprints in the script); key-only SSH
  (`PermitRootLogin prohibit-password` for a root admin, `forced-commands-only` with
  an admin user);
  `ufw` with 22, 80 and 443;
- `unattended-upgrades` for Debian's security updates, Caddy and `gh`, with a reboot at
  `REBOOT_TIME` (04:00) when an update needs one. shelfgauge itself never updates by
  itself;
- the user `shelfgauge`, `/srv/shelfgauge-hub` (and `-staging`) with a first
  `hub.toml` (the production one with about 70 % of the free disk as
  `max_total_bytes`: check it), the units and the Caddy sites;
- `update.sh` as `/usr/local/sbin/shelfgauge-hub-update`, and the user `deploy` for
  CI (below);
- the backup and the site check (below).

It installs no binary of its own: `--version` (or the first deploy) runs
`shelfgauge-hub-update`. A server set up by hand (a plain `/usr/local/bin/shelfgauge`)
is moved to the layout below with the same binary, and production restarts once.

**Binaries**: each version in `/usr/local/lib/shelfgauge/<version>/shelfgauge`; the
units start a link per hub, `/usr/local/bin/shelfgauge-hub` and `-staging`, so the two
hubs can run different versions; `/usr/local/bin/shelfgauge` follows production (for
`hub invite` and the other commands).

## Staging

A second hub on the same server for trying a version before your users get it: its
own name (`staging.example.org`, its own origin on the phones, so its reader app,
storage and sign-ins never mix with production's), port 8744, data directory
`/srv/shelfgauge-hub-staging` (throwaway: not backed up), and a short
`publication_expiry_days` ([`hub-staging.toml.example`](../deploy/hub/hub-staging.toml.example)).
Use it from a test library only; a library of real people stays on production.

A build of your own reaches staging by hand, never production:

```sh
cargo build --release
deploy/hub/push-staging.sh root@server staging.example.org
```

For quick checks between releases a debug build does too: it is made in seconds and
its version shows the build number (`0.24.0+007`). Strip its debug symbols first (the
binary shrinks to about a third; the version stays) and pass it as the third argument:

```sh
cargo build
strip -o /tmp/shelfgauge target/debug/shelfgauge
deploy/hub/push-staging.sh root@server staging.example.org /tmp/shelfgauge
```

It copies the binary to `/usr/local/lib/shelfgauge/dev-<version>-<sha>/` (a build
needing a newer glibc than the server's is refused), copies the staging database,
switches the staging link, restarts the staging hub, waits until the new process
answers and runs `hub check`; on a failure the old binary and database come back.

A debug build's reading view also sends the app's log lines to the hub (only a debug
build has `POST /debug/log` and loads `assets/hub/debuglog.js`): what a script
passes to `window.sgLog(...)`, and errors in the page, each line tagged with the
page's random tag and the seconds since it loaded. They go into the staging hub's log
with the target `shelfgauge::client`:

```sh
ssh root@server journalctl -u shelfgauge-hub-staging --since -30min -o cat | grep shelfgauge::client
```

Hub commands for the staging hub use its own binary, which may be newer than
production's (and may have migrated its database):
`sudo -u shelfgauge /usr/local/bin/shelfgauge-hub-staging hub invite --data /srv/shelfgauge-hub-staging`.

## Installing a release

```sh
shelfgauge-hub-update [--dry-run] [--downgrade] vX.Y.Z [production|staging]
```

downloads the Linux archive of that GitHub release with its `SHA256SUMS` and
attestation bundle, checks the sum and the attestation with `gh attestation verify`
(made by `release.yml` for exactly that tag, on GitHub's runners; no token needed),
refuses a version older than the running one (unless `--downgrade`), copies the
database (`/var/lib/shelfgauge-hub-update/<hub>/hub-before-<version>.sqlite`, the last
three kept), switches the hub's link, restarts it, waits for `/api/info` to answer the
new version and runs `hub check`. If the hub does not come up, the old link and the
database copy come back and the command fails. `--dry-run` stops after the checks.

Update the hub before the libraries: a new hub accepts what the previous release's
libraries send, and the phones get the new reader app from the hub by themselves.
[`test-update.sh`](../deploy/hub/test-update.sh) tries a good update, a damaged
archive, a binary that does not start and a downgrade on the staging hub.

## Deploying from CI

[`deploy.yml`](../.github/workflows/deploy.yml) puts each release on the server: when
the Release workflow succeeds for a tag (or by hand, with a version) it updates
staging, then waits for a reviewer before production. It connects as the user
`deploy`, whose keys can run nothing but `shelfgauge-hub-update`, each for one hub:

```
command="/usr/local/sbin/shelfgauge-hub-update production",restrict ssh-ed25519 AAAA... shelfgauge-deploy-production
command="/usr/local/sbin/shelfgauge-hub-update staging",restrict ssh-ed25519 AAAA... shelfgauge-deploy-staging
```

The job sends only the version; the script takes nothing else (no options) and runs
itself as root through one `sudoers` line that allows exactly those arguments. A
leaked key can install an official, attested release on its own hub, nothing more.

Setting it up:

1. two keys (`ssh-keygen -t ed25519 -N '' -C shelfgauge-deploy-production -f production`,
   the same for staging); the public halves into `setup.env` (`DEPLOY_SSH_KEY`,
   `DEPLOY_STAGING_SSH_KEY`), then `setup.sh`;
2. in the repository's Settings → Environments: `public-hub-staging` (no reviewer)
   and `public-hub` (you as required reviewer), both limited to the branch `main` (the
   workflow runs from it, also when a tag started the release), each with the secret
   `DEPLOY_SSH_KEY` holding its private key;
3. repository variables `DEPLOY_HOST` (the server's address) and
   `DEPLOY_KNOWN_HOSTS` (its host key lines, from `ssh-keyscan`, compared with the
   fingerprint on the provider's console): the job never accepts an unknown host key.

Without `DEPLOY_HOST` the workflow skips (a fork, or no server yet). The automatic
start uses `deploy.yml` from the default branch.

[`attest-check.yml`](../.github/workflows/attest-check.yml) tries the attestation
steps on two small files and verifies the bundle as `update.sh` does, on a push to
`main` that changes `release.yml`, itself or `update.sh` (or by hand): a problem with
the attestation shows up with CI, before a tag is pushed.

## Backups

The database and the books' blobs are the hub (all encrypted on the phones' side; the
database also holds account password hashes and wrapped keys). `setup.sh` offers two
ways, `BACKUP` in `setup.env`:

- **`pull`**: a computer of yours fetches the backup. Its key (`BACKUP_SSH_KEY`) has a
  forced command in root's `authorized_keys`,
  [`shelfgauge-hub-backup-send`](../deploy/hub/shelfgauge-hub-backup-send), which
  writes one tar stream (an online `.backup` snapshot of the database first, `hub.toml`,
  `terms.txt`, `blobs/`) whatever the client asks. On that computer,
  [`backup-pull/`](../deploy/hub/backup-pull/) stores it in a
  [restic](https://restic.net/) repository daily (a systemd user timer; 7 daily,
  4 weekly, 6 monthly snapshots; a check on Sundays; Healthchecks.io pings).
- **`restic`**: the server pushes the same data nightly to a restic repository at
  another provider (an SFTP storage box, S3, Backblaze B2), with its settings and the
  provider's credentials in `/etc/shelfgauge-hub/backup.env` and the password in
  `/etc/shelfgauge-hub/restic-password` (keep a copy off the server; without it the
  backups cannot be read). Give the server a key that cannot delete, so whoever takes
  it over cannot wipe the backups. With Backblaze B2 (10 GB free) through its
  S3-compatible API:

  ```sh
  b2 account authorize                      # the master application key, on your computer
  b2 bucket create --lifecycle-rule '{"daysFromHidingToDeleting": 30, "daysFromUploadingToHiding": null, "fileNamePrefix": ""}' your-bucket allPrivate
  b2 key create --bucket your-bucket shelfgauge-hub-server listBuckets,listFiles,readFiles,writeFiles
  ```

  restic then only hides files it no longer needs, and B2 deletes a hidden version
  30 days later: 30 days to notice. `backup.env` gets
  `RESTIC_REPOSITORY=s3:https://s3.<region>.backblazeb2.com/your-bucket/shelfgauge-hub`
  (the endpoint is on the Buckets page), the key as `AWS_ACCESS_KEY_ID` and
  `AWS_SECRET_ACCESS_KEY`, and `AWS_DEFAULT_REGION=<region>`.

With another `BACKUP` than `pull`, `setup.sh` removes the pull backup's key line from
root's `authorized_keys` (keeping a copy) and `shelfgauge-hub-backup-send`.

Keep the backups at another provider than the server: a provider's own backup lives
in the same data centre and ends with the account.

**Restoring** (try it once, into the staging hub): stop the hub, put `hub.sqlite`,
`hub.toml`, `terms.txt` and `blobs/` into the data directory (owned by `shelfgauge`;
no `hub.sqlite-wal` or `-shm` next to it), start it. For staging, keep its own
`hub.toml` (port 8744, its name). From a pull backup:

```sh
restic dump latest /hub.tar | tar -x -C restored/
sqlite3 restored/hub.sqlite 'PRAGMA integrity_check;'
```

A hub restored from an older backup lacks the members' newest notes and places: the
libraries keep a sealed copy of them (`backup.sqlite`, opaque to the library too), and
a library's admin puts one member's back with `shelfgauge profiles restore-backup
<name>`; the hub takes them only into an account whose devices have written nothing
since. The devices themselves hold everything they synced and send it again.

## Checks

[`shelfgauge-hub-watch`](../deploy/hub/shelfgauge-hub-watch) (every 5 minutes, as an
unprivileged user) fetches `https://<hub>/api/info` over each address in DNS (IPv4 and
IPv6), checks `accepting`, the certificate's days left (Caddy renews 30 days before),
the hub's own warnings and the disk, and pings a Healthchecks.io check
(`WATCH_HC_URL`); a problem pings `/fail` with the list, and no ping at all (the
server down or suspended) is noticed by Healthchecks itself.

The hub's warnings (those of `shelfgauge hub status`: storage above
`[watch] storage_percent` of `max_total_bytes`, more limit refusals in an hour than
`refusals_per_hour`, a library's mailbox above `mailbox_percent` of
`[lending] max_mailbox_bytes`, mail paused by the operator,
`hub.toml` changed but not reloaded) come from the file named by
`[watch] status_file`, which the hub rewrites every minute
(`/run/shelfgauge-hub/watch.txt`, the unit's `RuntimeDirectory`; the watch user cannot
read the data directory). A file older than 5 minutes is a problem too. In
`/etc/shelfgauge-hub-watch.env`, `STATUS_FILE` names another file (`none`: no such
check, for a hub before 0.26) and `DISK_PERCENT` the disk threshold (default 80).

## Operating a hub

Everything is done on the server with the hub's CLI, as the hub's user
(`sudo -u shelfgauge shelfgauge hub <command> --data /srv/shelfgauge-hub`); there is
no web panel. Only people with a shell on the server can run it, and it reads and
writes the hub's database directly, so a running hub sees each change at its next
request. The commands show metadata in aggregate and by internal numbers (no handles,
names or addresses, except the one an account command is given).

**Settings** (`hub.toml`): every limit is a setting. `shelfgauge hub check` (without
a URL) checks the file as a start would: unknown keys and caps that contradict each
other (a per-token cap above the hub's, a library quota or blob above
`max_total_bytes`) are errors; open registration without `max_libraries`,
`max_total_bytes`, a proof of work or a pace is a warning. `systemctl reload shelfgauge-hub` (or
`shelfgauge hub reload`, which checks the file and sends SIGHUP to the process named
in `hub.pid` while it holds `hub.lock`) puts the file in force without a restart, so held calls and
the in-memory rate limits stay; an invalid file changes nothing, and the log says
why. The `[server]` keys and `limits.max_blob_bytes` need a restart (the log names
them). `shelfgauge hub limits` lists each value in force, whether it comes from the
default or `hub.toml`, the limits fixed by the protocol (record and catalog sizes,
`wait_max`, the pairing time), and the libraries with quotas of their own.

**State**: `shelfgauge hub status` (or `--json` for scripts) tells whether the hub
serves (a held `hub.lock` and a status row it writes every minute), its version,
libraries (suspended, new in the last hour and 24 h, in probation, holding their
handles, a pause of registration) and accounts, storage against `max_total_bytes`,
held calls, requests refused by a limit (today by kind, and in the last hour; counted
in memory, so a restart starts them at 0), the day's traffic (access requests,
records into mailboxes, answers, reads of catalogs for other libraries, shared copies
and their reads, letters by people, libraries' replies and automatic letters), the
records and bytes in all mailboxes and the people granted access, and warnings: not
serving, `hub.toml` changed but not reloaded, storage, refusals or a mailbox over
`[watch]`, mail paused, no room for libraries.
`shelfgauge hub libraries` lists every library with its state, age, last activity,
accounts of `max_members`, books and bytes against its quota, and its traffic of the
day when it had some; `shelfgauge hub library <n>` shows one with its mailbox, the
people granted access, the day's counters and refusals, and the operator log's entries
about it. The day's counters are per library and never per person: the serving hub
keeps them in memory and writes them once a minute into the database (only the
current UTC day; a new day starts empty, nothing older is kept). Refusals by a limit
are counted for the library whose token, reply token or catalog was refused, those
of its people's devices apart. A group letter counts as one letter, and as one refusal
when a limit refused any of its copies. The library's admin sees on **Dashboard → Hub**
only what the library itself did (requests and letters received, its answers, replies
and automatic letters, reads of its catalog, its own refusals), never its people's
requests, letters or refusals.

**Acting on a library** (the order of the concept: reversible first):

- `shelfgauge hub library <n> suspend --reason "<text>"` makes the library and all its
  accounts read only: its members keep signing in, reading and exporting their data,
  but nothing new reaches the hub (books, marks and positions, invites, a new handle,
  deleting); `resume --reason` lifts it.
- `shelfgauge hub account <name.library> suspend|resume --reason` does the same for
  one person (a complaint sent to the operator's contact); the library's own account
  goes with its library. `hub account <name.library> delete --reason` deletes a
  suspended account (`--now` deletes one that is not).
- `shelfgauge hub library <n> reset-keys --reason "<text>"` removes a library's
  public keys and card, only when its admin asks (a lost computer without a backup):
  the library then publishes new keys by itself, and everyone who looked it up before
  is warned that its keys changed unsigned. A library never replaces its keys
  without a change signed by its current ones.
- `shelfgauge hub delete-library <n> --reason` deletes a suspended library;
  `--now` deletes one that is not (plain abuse).
- `shelfgauge hub quota <n> --max-bytes … --reason` and
  `shelfgauge hub takedown <publication-id> --reason` as before, now with a reason.

The library's admin sees every action on the library or its accounts, with the reason,
on **Dashboard → Hub** (the hub keeps the newest 50 per library); the
members see a suspension on their **My account** page. Every managing command
(`invite`, `takedown`, `quota`, `suspend`, `resume`, `delete-library`, the account
commands, `notice`, `reload`, `registration`, `deny`, `probation`, `establish`,
`unestablish`, `reset-keys`, `mail`) is written to an append-only log in the database:
`shelfgauge hub log` (`--library <n>`, `--limit`). The reasons stay in the database
(the log and the library's notices) and never go to the journal.

**Registration and probation** (`[libraries]`): `registration` is `invite` (a code
from `shelfgauge hub invite` for each library), `open` (anyone) or `closed` (nobody,
not even with a code). With open registration:

- Each new library pays with a proof of work: the hub gives out a challenge (signed
  with the hub's secret, valid for 5 minutes, spent once), and the library's computer
  solves 16 SHA-256 puzzles of `registration_pow` bits (18: about 3 s on a weak
  computer, under a second on a recent one; each bit doubles it). The check costs the
  hub 16 hashes. It does not stop a botnet, it makes each library cost something.
- The hub-wide pace: when the libraries created in the last hour reach half of
  `new_libraries_per_hour`, the puzzles get one bit more, at three quarters two; at
  the limit registration pauses (`503 registration_paused` with `Retry-After`) until
  the hour's count falls below it. The count is in the database, so a restart keeps
  it. A library waits out a pause by itself, up to an hour.
- `new_libraries_per_address_per_day` stays as the per-client limit (in memory).

Every new library (open or by invite) is on probation for `probation_days` (14): at
most `probation_max_bytes` (256 MiB, below a smaller quota), `probation_max_members`
(6) accounts and `probation_invites_per_day` (3) invites of new members a day
(`invites_per_day`, 10, after it; password resets are not counted). `max_members` (16) may be
up to 64; with 10 invites a day such a library takes about a week to invite everyone. Meanwhile it writes
to no other library and takes no requests. The library's admin reads "new library"
instead of "probation": the form before the registration shows both sets of limits, and
**Dashboard → Hub** the days left and the limits now and after. `probation_days = 0`
means no probation for any library, also one whose end was set by hand. The client's
network (an IPv4 /24 or IPv6 /64, never the address) is kept during probation only:
`hub libraries` and `hub library <n>` show it, the daily sweep erases it. A library
nobody used (no sign-in on a device in the reader; no book published; its own
syncs and catalog, and the device of the library's computer made at the
registration, do not count) is deleted after
`unused_library_days` (7), and its handle is free at once; the library says the date
on its **Dashboard** before, and why after (**Settings → Hub**), and never registers again by
itself. A handle that looks like a taken one (`0`→`o`, `i` and `1`→`l`, `rn`→`m`, `-`
and `_` dropped) is refused; member names are not folded.

**Addresses are permanent.** A person's name in their library never changes, and a
library's handle only before its first use, to correct a mistake. When someone is
deleted, nobody soon gets their address, so letters meant for them do not reach a
stranger:

| Deleted (by its holder, the admin, the operator or expiry) | Its address is held |
|---|---|
| A person, in any library | `[libraries] name_reuse_days` (180) |
| A library nobody used | not at all |
| A library that was used, not established yet | `name_reuse_days` |
| An established library | `handle_reuse_days` (0 = never given again) |

0 means never for both settings. A library is **established** once it was used, its
probation ended and it was online (a request by its own token) on
`established_active_days` (30) different UTC days. This says nothing about who is behind
it; the reader never calls it "verified". A held handle keeps its lookalikes too. A
look-up of a held address answers "no longer here" (`gone`), so any signed-in reader can
learn that someone had it. The library's admin sees the held names on
**Settings → Hub**. Nobody releases one early, the operator neither; the daily run frees
them, so up to a day after their term. Names freed by a hub of 0.27 or before are not
held.

**The hub's own DNS name is permanent too:** it is the end of every address
(`olga.smiths@hub.example.org`), and nothing forwards addresses to a renamed hub. Choose
one you will keep.

- `shelfgauge hub registration` shows the rule, the pause, the proof of work, the new
  libraries of the last hour and day, those in probation and the established ones; `hub registration open|invite|closed --reason` writes `hub.toml` and makes
  the serving hub reload it; `hub registration pause --for 2h --reason` refuses new
  libraries for a while whatever the setting, `resume --reason` lifts it.
- `shelfgauge hub deny add|remove <network> --reason` (an address or a CIDR range)
  refuses new libraries from a network; `hub deny` lists them.
- `shelfgauge hub probation <n> end|extend --days N --reason` ends a library's
  probation now or lengthens it (refused while `probation_days` is 0); `hub library <n> establish|unestablish --reason` makes
  it established or takes that away by hand (an unestablished library counts its
  days online from 0 again). The library's admin is told each with the reason.

**Looking libraries up** (`[lookup]`): a signed-in reader finds a library on this hub
by its address (`/to#smiths`). `per_hour` (60) limits look-ups per account,
`unknown_per_day` (20) the answers "no such address" and "no longer here" per account (once used up, every
look-up of that account is refused for a day, so guessing handles stops; since 0.28 a
library may look another one up too, to trust it, with the same numbers per library),
`max_card_bytes` (2048) the size of a library's signed card and `max_key_changes`
(100) the signed key changes the hub keeps per library (beyond it, Change library keys
is refused). 0 means no limit, except for the card. The journal never names what was
looked up.

**Other hubs** (`[network]`, since 0.29): this hub and others exchange signed calls, so
that their people can find each other's libraries by the address (`smiths@other.example`).
Between hubs go the look-up of a library or a person, requests to a library and its answers,
and letters. The catalog and the books themselves the reader reads from the other hub directly.

- **The name.** Other hubs know this one by `network.name`, the right part of its people's
  addresses. Empty means the entry of `server.allowed_hosts`, if there is exactly one. With
  several names, or below a path (`base_path`), nothing is exchanged and `hub status` says
  so. A library that uses the hub by another of its names cannot be found from other hubs.
- **With whom.** `exchange = "open"` (the default) means every hub you did not deny,
  `"listed"` only those you allowed, `"off"` none. `shelfgauge hub peers` lists the hubs
  this one met; `hub peers allow|deny <hub> --reason` changes the list. `deny` holds in
  every mode and for the names below the denied one too.
- **Keys.** The hub makes a signing key once and keeps it in `hub.sqlite`, so your backup
  holds it: whoever has the backup can speak in your hub's name. Another hub's key is read
  from it over HTTPS at the first contact and kept. If that hub later publishes another
  key, the exchange with it stops both ways and `hub status` (and the watch script) warns.
  Ask its operator by another way than the hub, compare the start of the new key,
  which `hub peers` shows here and on their hub, then run `hub peers forget-key <hub> --reason`. After that, whoever
  holds that name is taken for the old hub, with everything its people were given here: if
  the name changed hands, use `deny` instead.
- **Outgoing calls.** The people here type the names of the hubs this one calls. It calls
  only DNS names over HTTPS on port 443 at public addresses, takes no proxy from the
  environment and follows no redirects. The server needs outgoing HTTPS. `private_peers`
  names hubs exempt from this, for a home network; do not put a name there that you do not
  run yourself.
- **Requests.** Your hub passes a person's sealed request on and vouches for who sent it;
  the other hub does the same for its people. Their requests come only to libraries whose
  program reads them, count like those of people here (`[lending]`), and those of one hub
  fill at most a quarter of a library's mailbox. A library's answers go back the same way.
  Its admin decides on each one, or trusts the other library; the mode Automatic does not
  cover people of other hubs.
- **Letters** between hubs follow the rules of `[mail]` on both: each counts them for the
  sender. A person takes letters of another hub only from people they wrote to or allowed, and
  from a library they wrote to or asked for access; the other hub's word is not enough. Group
  conversations stay on one hub. `library_letters_per_day` also bounds a library's calls about
  its letters to other hubs, refused ones and looks for a mail key included: an automatic
  letter takes two, so it reaches about 250 people of other hubs a day by default.
- **Direct reads.** Someone with access to a library of another hub reads its catalog and its
  shared books from that hub, not through yours. That hub sees their IP address and when they
  read; the reader says so before the request. Your hub lets the reader of another hub read
  only if it exchanges with that hub. A reverse proxy must pass `OPTIONS` requests and must
  not add `Access-Control-*` headers of its own.
- **Limits.** `requests_per_peer_per_day` (1000) for one hub's look-ups, letters and new requests to
  this one (its answers, withdrawals and removals have ten times that, apart),
  `requests_per_account_per_day` (50) for one person here, `new_peers_per_day` (50) for
  hubs met for the first time, counted apart for your people and for strangers
  (a hub you allowed is not counted). One person, and strangers at one address, meet at most
  20 new hubs a day. New
  libraries reach other hubs after their probation.
- **What the other hub learns:** of a look-up this hub's name and address and the handle
  looked up, not who asked. Of a request the sender's address, their and their library's
  numbers on this hub, the library asked and the times, and once they have access their IP
  address whenever they read; of a letter the same about its sender
  and recipient. The request and the letter themselves are sealed. They are kept there by that hub's rules, not by yours: say so in your terms of use.

**Libraries' mailboxes** (`[lending]`): a signed-in reader writes to another library
on this hub (for now a request for access to its catalog, sealed to the library's
key; the hub stamps the sender from the device's token). `access_request_days` (30)
is how long a request waits for its answer (and how long libraries keep keys they
replaced); `max_record_bytes` (4096, at least 3072: the longest message needs it) the largest record and `max_mailbox_bytes`
(1048576) the most a library's mailbox holds (counted in `max_total_bytes`, not in
the library's quota); `access_requests_per_day` (10) the new requests per account and
day, besides one open request per account and library. A request carries a reply
token, with which the library writes its answers into the requester's account:
`reply_writes_per_day` (50) and `reply_records` (20, kept at once) per token, in the
requester's library's quota. `max_grants` (500) read tokens and `max_blocks` (1000)
blocked accounts per library. 0 means no limit for the counts.
`reads_per_minute` (120, 0 = no limit) is how many blobs of a library's catalog for
other libraries one person with access may fetch per minute (`429` past it).
**Sharing books between libraries** is off by default: `outsiders = true` lets a
person with access to another library's catalog ask for a book of it
(`book_request`), and that library (if its admin switched sharing on) put a copy on
this hub that only read tokens of its own grants can fetch. Decide it before you
switch it on: a library answers for what it shares, but the copies are on your server
(see the terms of use's section on sharing). `book_requests_per_day` (3, 1–100) books a
person may ask one library for per day (and as many open at once);
`book_request_days` (7, 1–30) how long a book request waits; `max_lent_copy_days`
(3, 1–30) how long a shared copy stays (never extended: it goes at its time, whatever
its reads); `book_reads_per_minute` (600, 0 = no limit) blobs of shared copies one read
token may fetch per minute. Switching it off again refuses new requests, uploads and
reads (`403 sharing_off`); copies still on the hub go at their time.
`grant_reply_days` (365, at least 60) is how long a library may keep the reply token
of a person it gave access to: it renews it while the access lasts and releases it
when the access ends. A library takes requests only when its card says so (*On
request* in Settings → Hub); others answer `closed`. A library in
probation takes no requests and writes to no other library; a suspended one has no
mailbox. The journal
never names who wrote to whom.

**Letters** (`[mail]`): signed-in people write letters to people of this hub and to
libraries that take requests (*On request*); each letter is sealed on the device, so
the hub stores it without reading it and learns who writes to whom, when and its size.
`max_letter_bytes` (16384, 1024–65536) is the largest sealed letter: with a smaller one
the readers and the libraries refuse a longer text before sending it; a larger one does
not make letters longer (they keep the text to 6000 characters, which fits the default),
only room for larger groups;
`letters_per_day` (50) the letters per person and day; `new_correspondents_per_day`
(20) the people outside the writer's library they write to for the first time per day;
`library_letters_per_day` (500) the letters of all people of one library and its
replies per day (`429 mail_limit` past any of them). `quota_percent` (90, 1–100):
once the recipient's library stores this share of its quota, letters to its people
are refused (`quota`), so books come first. `library_reply_days` (30, 1–365) is how
long a library may reply after a person's last letter to it. A library never writes
first: besides its replies, its program sends automatic letters (a request arrived,
access granted, a book sent), and the hub takes those only for a person who wrote to
the library, has a request waiting there, or was granted access. They count in
`library_letters_per_day`; the library sends what is over the limit on the next days. `max_allowed` (500) and `max_blocks` (200) are the most people one person
allows and blocks. 0 means no limit for the counts. Everyone takes letters from their
own library; a person may also take them from the people they write to and allow.
A library in probation writes to no one outside it; a suspended person writes to no
one. The journal never names who wrote to whom.

**Group conversations** are letters to several people of this hub: each member gets
a sealed copy of their own, and the hub keeps no group, no list and no name. Joining
registers a pass with the person's account (the hub keeps only its hash, with no
group id), and a group letter is delivered by the pass alone, also inside one library;
leaving revokes it. A block and probation hold over a pass. `group_members` (20,
2–64) is the most members of a group, its starter included, and one request carries a
copy for each of the others. Above 20 the invites, which carry the list of members, need
a larger `max_letter_bytes`: 32768 is enough for 64, and the hub refuses a smaller one,
naming the size. Raise `group_members` only once your readers have this version of the
app (an older one cannot open a larger group's invitation), and do not lower it below the
size of groups people already have: their letters would be refused. Invitations count one
by one: with the default limits a person invites at most 20 people of other libraries a
day, and the reader keeps the rest for **Invite the rest** later. `groups_per_account` (50) the passes one person holds (`quota_exceeded`
at **Join** past it). A request with its copies counts as one letter of
`letters_per_day` and `library_letters_per_day`; an invite is an ordinary letter to
each person invited. Each copy counts in its recipient's library quota. From the
copies and the passes the hub can guess who is in a group together; it never learns
the name, the list or the text.

- `shelfgauge hub mail` tells whether mail is paused and shows the day's counts;
  `hub mail pause --for 2h --reason` refuses every letter (also within one library, to
  a group, and a library's automatic ones) and every record written into a mailbox or
  with a reply token for a while (an emergency, such as a wave of spam:
  `503 mail_paused` with `Retry-After`; libraries send their answers again by
  themselves after it), and `resume --reason` lifts it. Reading catalogs and taking
  back a request go on. The pause is no limit refusal, but `hub status` warns about
  it while it lasts.

**Telling everyone**: `shelfgauge hub notice "<text>"` sets one message (one
paragraph) that the libraries show on their **Dashboard** and the reader on
**My account** and once at its start; `--clear` removes it, and readers see the change
within a minute. `[operator] terms_version` names the version of the terms of use:
when it changes, the reader shows "the terms of use changed" once to everyone
signed in (and on the sign-in and invite pages).

**Terms of use**: a hub for people you do not know needs terms and a contact. `[operator]
name` and `contact` (an e-mail address or an `https://` URL) and the plain text file
`terms_file` are shown at `/terms` and in the reader. Write the text yourself, for your
jurisdiction; this project gives none. It should say what is stored (encrypted books and
notes; library handles, account names and times of use, which the hub can read), what the
limits are and when books and accounts are deleted, how to report abuse and how a takedown
works, and that there is no warranty.

**The journal**: hub events name libraries and accounts by internal number, never an
address, a handle or a reason. Keep it short: in `/etc/systemd/journald.conf`, set
`MaxRetentionSec=14day` (and `systemctl restart systemd-journald`), so two weeks of
request lines are all the server holds.

## Many libraries

**Open files**: every held call (a library's check, a reader's sync) is an open
connection from the proxy, so a hub holding `n` calls needs about `2 × n + 256` open
files. A process starts with the soft limit its parent gives it, often 1 024: the hub
raises its soft limit to the hard one at start and logs both
(`open files: soft 65536, hard 65536`). The units in `deploy/hub/` set
`LimitNOFILE=65536`; started otherwise, raise the hard limit yourself (`ulimit -Hn`,
or the container's `--ulimit nofile=65536`). When the limit is below what
`limits.max_held_calls` needs, the start, `hub reload`, `hub status` (the serving
hub's own limit) and `hub check` (the hard limit of the shell it runs in) warn.

**The database**: one connection writes, `[server] db_readers` read-only connections
serve the requests that only read (a sync with nothing new, the catalog, a book's
parts) beside it, so reads never wait for a write. `"auto"` (the default) is twice the
CPUs, 2 to 16; a number from 1 to 32 overrides it, and a change needs a restart. When
someone was last seen (a device, an account, a library) and when a book was last
opened are written once a minute, not by the request: a crash loses at most that
minute, and expiry counts in days.

**Limits that fit the server**: the machine limits `limits.max_held_calls`,
`limits.max_total_bytes` and `server.db_readers` take `"auto"` (the default of a new
hub.toml). The hub derives them from what it finds at its start and at `hub reload`
(never while it runs), each the smallest of its bounds: held calls from the open-files
limit (half of it, less 256), a quarter of the memory (64 KiB a call; in a container
its cgroup's `memory.max`) and 5 000 per CPU; the storage as 70 % of the data
directory's disk (free space plus what the hub stores); the readers as twice the CPUs,
2 to 16. A number always wins; a hub.toml of 0.27 keeps its numbers until you change
them to `"auto"`. The start's log line `machine limits in force`, `hub limits`,
`hub status` (the serving hub's own) and `hub check` show each value with its source,
such as `limits.max_held_calls=10000 (auto: 2 CPUs, 3.8 GiB, 65536 files, 42.0 GiB
free)`. Windows and macOS tell less: there `auto` is the old default where the
machine is not known (4096 held calls, no storage limit). The policy limits
(quotas, `max_libraries`, registration, mail, expiry) are never derived; `hub check`
only notes how many libraries the storage holds at the full quota.

**HTTP/2 from the proxy**: the hub takes HTTP/1.1 and HTTP/2 with prior knowledge
(h2c) on the same port, so a proxy may carry many held calls over a few connections
(Caddy: `reverse_proxy h2c://127.0.0.1:8743`). The kit's `Caddyfile` stays on
HTTP/1.1 until a load test shows what h2c gains.

**The database's memory**: each connection (the writer and the readers) gets an
equal share of an eighth of the memory as SQLite's page cache (2 to 256 MiB each)
and maps up to a quarter of the memory of the database file (at most 1 GiB; the
mapped pages are the system's page cache, shared by all of them). The WAL is copied
back once a minute on a connection of its own, so a request's commit rarely does it
while others wait for the writer. Nothing to set: the values are in the debug log at
the start (`database settings`).

**Load shedding**: the formulas cannot know how fast the CPU is, nor what the proxy
takes of it, so the hub also watches how long requests wait for the database. When
the smoothed wait passes `limits.shed_wait_ms` (500), the reads of devices and of
other libraries' readers get `503 busy` with `Retry-After: 5`, which the reader and
the library take as a moment out of reach, without an error. Writes, syncs
(`/api/sync`, held or not), held checks, a library's own requests and `/api/info`
are never shed: a held call costs the database nothing while it waits.
It stops once the wait has stayed under half the threshold for 10 s. `hub status`
shows the minute's median and 95th percentile wait and the sheds of the last hour;
any shed is a warning (and so a mail from `shelfgauge-hub-watch`): the server is too
slow for its libraries. `0` turns shedding off.

**What to watch**: `hub status` warns about each of these, and so does
`shelfgauge-hub-watch` by mail: open files short of what `max_held_calls` needs,
held calls near their limit (clients then check every 15 to 30 s instead, which
costs more), the storage percent, and any shed. The 95th percentile wait for the
database should stay at 0 or a few ms; growing towards `shed_wait_ms`, the server
is near its end. The process's resident memory (RSS) includes the mapped database
file (`mmap_size`), which is the system's page cache, not the hub's own memory: a
hub with a 2 GB database may show over 1 GB without any pressure.

**How far one server goes** (a load test of 0.28 on a laptop, the hub pinned to 2
cores, the database on tmpfs): 3 000
small libraries with 10 500 devices online, an evening's reading, take about 40 % of
one core, with answers under 10 ms for 95 % of them; 1 000 mid-size libraries
pushing a position a minute per device take about a third of a core. TLS in the
proxy comes on top (not measured). In a container, give the hub its own
`--ulimit nofile=65536` and a memory limit (`memory.max`, which `auto` reads).

## Other proxies

nginx works too: pass `proxy_set_header Host $host;` and
`proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`, and add the proxy's
address to `trusted_proxies` if it runs on another machine. The hub holds a
library's check and a reader's sync open for up to 25 s (long polling, 0.25): keep
`proxy_read_timeout` above that (nginx's default 60 s is fine). Caddy needs no
setting. Under a path
(`https://example.org/hub/`), set `[server] base_path = "/hub"` and let the proxy pass
the path unchanged.
