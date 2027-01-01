<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

## Server (NixOS)

Not on NixOS? See [Server (other systems)](./manual.md).

Add the flake to your system configuration:

```nix
{
  inputs.pressbox.url = "github:red-oxide/pressbox";
}
```

pressbox pins its own inputs with [tack](https://github.com/manic-systems/tack)
rather than flake inputs, so there is nothing to `follows`. It builds with its
own nixpkgs, which is what the red-oxide Cachix cache has builds for.

Then import `inputs.pressbox.nixosModules.default` and declare your feeds:

```nix
{
  services.pressbox = {
    enable = true;
    refreshInterval = 1800; # seconds, per feed

    feeds = {
      lwn = "https://lwn.net/headlines/rss"; # shorthand for { url = ...; }
      nixos = {
        url = "https://nixos.org/blog/announcements-rss.xml";
        title = "NixOS";
        tags = [ "nix" ];
        refreshInterval = 3600; # this feed only
      };
    };
  };
}
```

### Users

For a household or friends, declare users. Everyone gets the shared `feeds` plus
their own, with their own read and starred state, devices and pairings. Nobody
sees another user's feeds or state, and a URL several people follow is fetched
once.

```nix
{
  services.pressbox.users = {
    chris = {
      admin = true; # can approve devices for anyone
      feeds.hn = "https://news.ycombinator.com/rss";
    };
    anna.feeds.recipes = "https://example.com/recipes.xml";
  };
}
```

Without `users` there is a single admin user named `default`. When you first
declare users, the existing data (read state, stars, devices) goes to the first
admin. Removing a user deletes their devices and state. Users come only from the
config; nobody signs up.

Moving from another reader? Export OPML from it and run
`pressboxctl opml-to-nix subscriptions.opml > feeds.nix`, then
`services.pressbox.feeds = import ./feeds.nix;`. To add a site whose feed URL
you don't know, `pressboxctl discover https://example.org` finds its feeds and
prints them as Nix.

Apps can ask for a feed. `pressboxctl requests` lists what people asked for, as
Nix to paste into `feeds` or into one person's `users.<name>.feeds`. A request
goes away once the person who asked follows the feed, or with
`pressboxctl dismiss`.

Some feeds carry only a summary or the first paragraph. For those, set
`fullText = true` on the feed: pressbox fetches each new item's page and keeps
its main content (the article, without navigation, ads or comments), sanitized
like feed HTML. Clients show it in place of the feed's text, and search covers
it. Pages without enough text to be an article keep the feed's own text.

Article pages, and the chapters and transcripts podcasts link to, are URLs the
feed supplies, so pressbox only fetches them from public addresses, and never
from one of the server's own (a public address included): a feed can't point it
at your router or another service on your network, or at a service on the server
that the firewall keeps from the internet. Behind NAT, the router's public
address isn't one of the server's; if the router forwards ports back to it,
those services are as reachable as from anywhere else. If a feed on your own
network links to pages there, set `fetchPrivateAddresses = true`. Feeds
themselves are fetched from wherever their `url` says.

Feed ids (the attribute names) may contain letters, digits, `-` and `_`. The
generated config is checked by `pressboxd --check` at build time, so a bad feed
fails `nixos-rebuild`, not the service.

Removing a feed (for everyone, or from one user's `feeds`) deletes its items for
those users, except starred ones: the feed stays under "removed" in their
clients until they unstar them. Adding it back resumes it.

| Option | Default | Notes |
| ----------------------- | ----------- | ------------------------------------------------------------------------ |
| `address` | `127.0.0.1` | `0.0.0.0` or `::` to listen on all interfaces |
| `port` | `8470` | |
| `openFirewall` | `false` | |
| `refreshInterval` | `1800` | Seconds, 60–86400; feeds can set their own |
| `maxItemsPerFeed` | `500` | Starred items are never pruned |
| `maxAgeDays` | `null` | Remove items older than this (starred ones stay) |
| `behindProxy` | `false` | Behind a reverse proxy or `tailscale serve`; see [Pairing](./pairing.md) |
| `publicUrl` | `null` | Where the internet can reach this server, for [feeds that push](#feeds-that-push) |
| `fetchPrivateAddresses` | `false` | Also fetch what feeds link or redirect to from private addresses |
| `backup.enable` | `true` | Daily copy to `/var/lib/private/pressbox/backups` |
| `backup.schedule` | `daily` | systemd OnCalendar |
| `backup.keep` | `14` | |
| `watchdogSec` | `60` | 0 turns the watchdog off |
| `socketActivation` | `false` | Feeds refresh only once the first client connects |
| `users` | `{}` | `<name>.admin`, `<name>.feeds`; see [Users](#users) |
| `tokenFile` | `null` | Optional static token; acts as `tokenUser` |
| `tokenUser` | `null` | The user the static token signs in as; null is the first admin |
| `pairing` | `true` | Let new devices ask to pair; see [Pairing](./pairing.md) |
| `configFile` | read-only | The generated `pressbox.toml`, for inspection |

For the Apple app, serve pressbox over HTTPS. iOS only allows plain HTTP to
local network addresses; the Android app allows it but warns outside the local
network or a tailnet. `tailscale serve --bg 8470` is the least work; a reverse
proxy with ACME works too.

### How feeds are fetched

Each feed has its own schedule. Fetches are conditional (ETag and
Last-Modified), and a server's `Cache-Control: max-age` can stretch the wait but
never shorten it below the interval. A failing feed backs off: the delay doubles
with each failure, up to a day, and `Retry-After` on a 429 or 503 is honored.
`pressboxctl status` and the clients show failing feeds.

When a server says a feed has moved for good (a 301 or 308 redirect), pressbox
keeps fetching it through the redirect, and `pressboxctl status` lists the new
address so you can change the feed's `url`. A changed `url` is a new feed to
pressbox: starred items are kept, but the rest are fetched again and start
unread. A feed that is gone for good (410) is listed too, and is only tried once
a day.

#### Feeds that push

Many blogs and podcasts have a hub that says when they change
([WebSub](https://www.w3.org/TR/websub/)). If the internet can reach your server,
say where, and new items arrive within seconds:

```nix
{
  services.pressbox.publicUrl = "https://rss.example.org";
}
```

pressboxd then asks each feed's hub to call it, and fetches the feed when it
does. It doesn't use what the hub sends, so a hub can't make up items. Such feeds
are still fetched every four hours (or less often, if their interval is longer),
in case a hub goes quiet. `pressboxctl status` says how many feeds push.

Hubs only call paths under `/websub/`, so nothing else has to be public. With
Caddy, for a server that is otherwise private:

```
rss.example.org {
	handle /websub/* {
		reverse_proxy 127.0.0.1:8470
	}
	respond 404
}
```

Without `publicUrl`, feeds are fetched on their schedule and no hub is asked.

Feed HTML is cleaned when it is stored: scripts, styles, iframes, forms and
event handlers are dropped, links get `rel="noopener noreferrer"`, relative URLs
are made absolute, and tracking pixels (1×1 images and known tracker hosts) are
removed. Every item's text is indexed for full-text search.

Each feed keeps its newest `maxItemsPerFeed` items. With `maxAgeDays` set, items
published longer ago are removed too, and not stored when a feed still lists
them. Starred items are kept either way.

Feed and episode artwork is fetched when a client first asks for it, scaled
down, and kept in `/var/cache/pressbox`, so clients load small images from the
server rather than large ones from every podcast's host. Artwork nobody has
looked at for two months is deleted. The directory isn't backed up and can be
emptied at any time.

### systemd

pressboxd integrates with systemd directly:

- **Readiness and status.** It is a `Type=notify` service, and
  `systemctl status pressbox` shows its own status line, e.g.
  `12 feeds, 2 users, 3 new at 14:30, 1 failing`.
- **Watchdog.** It pings systemd's watchdog only while its database answers, so
  a wedged server is restarted automatically.
- **Credentials.** `tokenFile`, if set, reaches it through `LoadCredential`, so
  the secret can stay readable by root only.
- **Journal.** Logs go straight to the journal with proper priorities:
  `journalctl -t pressboxd -p warning`.
- **Backups.** `pressbox-backup.timer` runs `pressboxctl backup` on schedule.
- **Socket activation (optional).** With `socketActivation = true`, systemd owns
  the port, so it stays open across restarts.

Outside systemd all of this is skipped and pressboxd runs the same by hand; see
[Server (other systems)](./manual.md).

### Restoring a backup

Backups are complete SQLite databases, written with `VACUUM INTO`, in
`/var/lib/private/pressbox/backups` (`/var/lib/pressbox/backups` to the
service), named by time: `pressbox-20261217T030000.000.db`. `pressboxctl backup`
takes one on demand. To put one back, as root (`sudo -i`):

```sh
# Stop pressboxd and the backup timer, and pressbox.socket too if
# socketActivation is on.
systemctl stop pressbox-backup.timer pressbox.service
cd /var/lib/private/pressbox

# Keep the current database, with its -wal and -shm files, in case.
mkdir before-restore
mv pressbox.db* before-restore/

# The backup is already owned by pressbox's user; keep that and its mode.
cp --preserve=mode,ownership backups/pressbox-20261217T030000.000.db pressbox.db

# Start it again (pressbox.socket instead, with socketActivation).
systemctl start pressbox.service pressbox-backup.timer
pressboxctl status
```

Copying a database over a running server, or leaving an old `-wal` file next to
the restored one, can corrupt it: stop first, and move the `-wal` and `-shm`
files along with the old database.

When pressboxd starts on the restored database, it:

- **applies the configuration again**, so feeds and users follow
  `services.pressbox` as it is now, not as it was at the backup;
- **runs any newer migrations**, so a backup from an older pressbox works. One
  from a newer pressbox than the one running refuses to start ("database
  schema version … is newer than this pressboxd");
- **goes back to the backup's devices**: devices paired since then need pairing
  again, and devices revoked since then work again until revoked once more
  (`pressboxctl devices`, `pressboxctl revoke`). Pending pairing codes are
  gone, as on any restart;
- **goes back to the backup's reading state**: read and starred items, podcast
  positions and Up Next are as they were then. Items published since come back
  at the next fetch.

Once it's running as expected, `rm -r /var/lib/private/pressbox/before-restore`.
