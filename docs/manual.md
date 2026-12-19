<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

## Server (other systems)

The [NixOS module](./server.md) is the easiest way to run pressboxd, but it only
writes a configuration file and a systemd service. Anywhere else, write those
yourself: run the [container image](#container), or
[install the programs](#without-a-container) and use the systemd unit. Either
way, start with the configuration.

### Configuration

Everything is in one file, `pressbox.toml`. Copy
[`contrib/pressbox.toml`](../contrib/pressbox.toml), which has every setting
with its default and a comment, and put your feeds in it:

```toml
listen = "127.0.0.1:8470"

[backup]
schedule = "daily"
keep = 14

[feeds.lwn]
url = "https://lwn.net/headlines/rss"

[feeds.nixos]
url = "https://nixos.org/blog/announcements-rss.xml"
title = "NixOS"
tags = ["nix"]

[users.chris]
admin = true

[users.anna.feeds.recipes]
url = "https://example.com/recipes.xml"
```

| Key | Default | Module option |
| ------------------------- | ------------------------------------------- | ----------------------- |
| `listen` | `127.0.0.1:8470` | `address`, `port` |
| `database` | `pressbox.db` in the working directory | |
| `refresh_interval` | `1800` (at least 60) | `refreshInterval` |
| `max_items_per_feed` | `500` | `maxItemsPerFeed` |
| `max_age_days` | unset: no limit | `maxAgeDays` |
| `behind_proxy` | `false` | `behindProxy` |
| `public_url` | unset: feeds are only polled | `publicUrl` |
| `fetch_private_addresses` | `false` | `fetchPrivateAddresses` |
| `pairing` | `true` | `pairing` |
| `token_file` | unset: no fixed token | `tokenFile` |
| `token_user` | unset: the first admin | `tokenUser` |
| `control_socket` | `control.sock` in systemd's runtime directory, else `pressbox.sock` beside the database | |
| `backup_dir` | `backups/` beside the database | |
| `cache_dir` | systemd's cache directory, else `cache/` beside the database | |
| `backup.schedule` | `daily` (or `hourly`, `weekly`) | `backup.schedule` |
| `backup.keep` | `14` | `backup.keep` |
| `feeds.<id>` | `url`, and optional `title`, `tags`, `refresh_interval`, `full_text` | `feeds` |
| `users.<name>` | `admin`, and `feeds.<id>` as above | `users` |

[Server (NixOS)](./server.md) explains what they do; feeds, users, private
addresses and restoring a backup work the same here.

Without the module nothing checks the file before it is used, so check it
yourself after a change, then restart pressboxd:

```sh
pressboxd --check --config pressbox.toml
```

A mistake, an unknown key included, is an error that names the line, and
pressboxd refuses to start with it.

**Backups.** With a `[backup]` section, even an empty one, pressboxd copies its
database to `backup_dir` whenever the newest copy there is older than
`schedule`. Restarts don't matter, and nothing outside pressboxd is needed. Leave
the section out to run `pressboxctl backup` yourself instead, as the module's
systemd timer does.

**Feeds from another reader.** Export OPML from it, and append
`pressboxctl opml-to-toml subscriptions.opml` to `pressbox.toml`.
`pressboxctl discover --toml https://example.org` finds a site's feeds and
prints them the same way.

### Container

`ghcr.io/red-oxide/pressbox` has `pressboxd` and `pressboxctl`, for x86_64 and
aarch64. The tags are `latest` and each release's version, such as `26.1.0`. The
examples use Podman, but any OCI runtime can run it.

In a container, pressboxd has to listen on every address of the container, so
set this in `pressbox.toml`; the published port decides who can reach it:

```toml
listen = "0.0.0.0:8470"
```

Then:

```sh
podman run -d --name pressbox \
  -p 127.0.0.1:8470:8470 \
  -v ./pressbox.toml:/etc/pressbox/pressbox.toml:ro,Z \
  -v pressbox-data:/var/lib/pressbox \
  --health-cmd 'CMD pressboxctl status' \
  ghcr.io/red-oxide/pressbox:latest

podman exec pressbox pressboxctl approve K7W-4QX
```

- pressboxd runs as user 8470, not root, so `pressbox.toml` (and `token_file`, if
  you use one) has to be readable by others: `chmod 644 pressbox.toml`.
- The database and backups are in the volume. For a directory of your own instead
  of a named volume, let Podman set its owner: `-v ./data:/var/lib/pressbox:U,Z`.
- Check a configuration with the image itself:
  `podman run --rm -v ./pressbox.toml:/etc/pressbox/pressbox.toml:ro,Z ghcr.io/red-oxide/pressbox --check`.
- `pressboxctl` reads `-` as standard input:
  `podman exec -i pressbox pressboxctl opml-to-toml - < subscriptions.opml`.
- pressboxd never fetches what feeds link to from private addresses or its own,
  but inside a container it only knows the container's. If the host has a public
  address, a feed can link to what the host serves there, so keep services that
  shouldn't be public behind its firewall.

**As a systemd service.** Podman turns
[`contrib/pressbox.container`](../contrib/pressbox.container) into a service
(a Quadlet). For your own user:

```sh
install -D -m 644 pressbox.toml ~/.config/pressbox/pressbox.toml
install -D -m 644 pressbox.container ~/.config/containers/systemd/pressbox.container
systemctl --user daemon-reload
systemctl --user start pressbox
loginctl enable-linger   # keep it running when you're signed out
```

It starts at boot, and `podman auto-update` (or `podman-auto-update.timer`)
moves it to new releases.

**With compose.** Put [`contrib/compose.yaml`](../contrib/compose.yaml) beside
`pressbox.toml` and run `podman compose up -d`. Nothing in it is specific to
Podman.

### Without a container

Install `pressboxd` and `pressboxctl` into `/usr/local/bin`. With Cargo, which
needs Rust 1.89 or later and a C compiler, from a checkout of the release you
want:

```sh
cargo build --release --locked -p pressboxd
sudo install -m 755 target/release/pressboxd target/release/pressboxctl /usr/local/bin/
```

Or with Nix, on any Linux. The programs stay in the Nix store, so the profile
keeps them from being collected, and the links put them where the unit looks:

```sh
sudo nix profile add --profile /nix/var/nix/profiles/pressbox github:red-oxide/pressbox#pressboxd
sudo ln -s /nix/var/nix/profiles/pressbox/bin/pressboxd /nix/var/nix/profiles/pressbox/bin/pressboxctl /usr/local/bin/
```

Then install the configuration and
[`contrib/pressbox.service`](../contrib/pressbox.service):

```sh
sudo install -D -m 644 pressbox.toml /etc/pressbox/pressbox.toml
sudo install -m 644 pressbox.service /etc/systemd/system/pressbox.service
sudo systemctl daemon-reload
sudo systemctl enable --now pressbox
sudo pressboxctl status
```

The unit is the one the module makes: it runs as a user of its own with no
access to the rest of the system, tells systemd when it is ready, and is
restarted if it stops answering. The database and backups are in
`/var/lib/private/pressbox`, so [restoring a backup](./server.md#restoring-a-backup)
goes as described there, without the timer. For a fixed token, uncomment its
`LoadCredential` line.

Not on systemd? pressboxd runs in the foreground, logs to standard error and
stops on SIGTERM, so any supervisor will do. Start it in the directory for its
data, and tell `pressboxctl` where the socket is with `--socket` or
`PRESSBOX_CONTROL_SOCKET`.

### HTTPS

The iPhone app needs HTTPS except on the local network, so put a reverse proxy
in front, and set `behind_proxy = true` so that pairing requests are limited by
each client's own address rather than the proxy's. With Caddy:

```
pressbox.example.org {
	reverse_proxy 127.0.0.1:8470
}
```

Or on a tailnet, `sudo tailscale serve --bg 8470`, also with
`behind_proxy = true`.

### Pairing

Start pairing on a client, then approve the code it shows:
`sudo pressboxctl approve K7W-4QX`, or
`podman exec pressbox pressboxctl approve K7W-4QX`. With more than one user, add
`--user anna`. [Pairing devices](./pairing.md) has the rest, and
[pressboxctl](./pressboxctl.md) every command.
