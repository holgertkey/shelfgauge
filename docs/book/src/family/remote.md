# Reading over your own network

This is another way to reach the library from a phone or a second computer: straight from
the computer with the library, without a hub.

| | Through a hub | Over your network |
|---|---|---|
| Computer with the library | may be off | must be on |
| Away from home | yes | with a VPN or your own web server |
| Reading offline | yes | no |
| Needs | a hub | a change in the settings |

It is off at first: shelfgauge answers only the computer it runs on.

## At home

1. Give an admin a library password: **My profile → Library password**. Everyone who will
   read from another device sets one too.
2. Open **Settings → Server** at the computer with the library.
   - **Listen on**: *The home network too*.
   - **Other names of this computer**: its address in the network, such as `192.168.1.20`.
   - **Other devices**: *Each person signs in with their library password*.
3. Press **Save and restart**.
4. On the other device open `http://192.168.1.20:8742/`, choose your profile and sign in.

`hostname -I` on Linux and `ipconfig` on Windows show the address. If the page does not
open, allow port 8742 in the computer's firewall.

> The connection is not encrypted. That may be fine in your own home network, but not in a
> network you share with strangers.

At the computer itself nothing changes: `http://127.0.0.1:8742/` asks for no password.

**Remember this device** keeps you signed in for more than a year. **Sign out on other
browsers** on My profile ends it everywhere. Settings and profiles can be changed from
other devices only if you allow it on **Settings → Server**.

## Away from home, privately

With [Tailscale](https://tailscale.com/) or WireGuard your devices are in one private,
encrypted network. Listen on this computer's address in it:

```toml
[server]
bind = "100.101.102.103"
auth = "password"
allowed_hosts = ["books-pc.tail1234.ts.net", "books-pc"]
```

Then open `http://100.101.102.103:8742/`, or the name with the port. shelfgauge then
listens only there, no longer on `127.0.0.1`.

## Under a public name

shelfgauge has no HTTPS of its own. Put a web server with HTTPS in front of it, on the same
computer, and leave `bind` at `127.0.0.1`. With [Caddy](https://caddyserver.com/) this is
enough:

```text
books.example.org {
	reverse_proxy 127.0.0.1:8742
}
```

```toml
[server]
auth = "password"
allowed_hosts = ["books.example.org"]
```

nginx must pass the original host name on:

```nginx
location /books/ {
    proxy_pass http://127.0.0.1:8742;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}
```

Here the library is under a path, so it also needs `base_path = "/books"` in `[server]`.
There must be nothing after the port in `proxy_pass`. In Caddy use `handle /books*`, not
`handle_path`.

Everything that comes through such a server counts as another device and needs a password.
All its visitors share one address, so add a limit on login attempts there if the name is
public.

## Through SSH

```sh
ssh -L 8742:127.0.0.1:8742 user@books-pc
```

Then open `http://localhost:8742/`. This counts as sitting at the computer, with no
password asked. Use it only where that is right.

> Making a library reachable for others makes its books available to them. Whether you may do
> that depends on the books' licenses, and it is your responsibility.
