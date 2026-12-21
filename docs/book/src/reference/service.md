# Logs and running as a service

## Starting by itself on Linux

With systemd, write `/etc/systemd/system/shelfgauge.service`:

```ini
[Unit]
Description=shelfgauge library
After=network.target

[Service]
ExecStart=/usr/local/bin/shelfgauge /srv/books
User=books
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The user must be able to read the books and write to `.shelfgauge`. Start the library once
by hand as that user, then:

```sh
sudo systemctl enable --now shelfgauge
```

## Logs

shelfgauge writes its log to the terminal and keeps no log files. Under systemd, read it with
`journalctl -u shelfgauge`.

Normally you see warnings and a line for each scan. `-v` adds a line for each request, `-vv`
every step with the time it took. `--log-format json` is for programs that collect logs. Set
the environment variable `NO_COLOR` to leave out colors.

The log names books by number or by their path in the library. It holds no passwords, no
search words and no text you typed.

## Finding an error

The page *Internal error* shows an error id. Search the log for it: the lines with the
same id say what went wrong. Please add them if you
[report the problem](https://github.com/holgertkey/shelfgauge/issues).
