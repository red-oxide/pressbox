+++
title = "Declare feeds and users"
description = "Your feeds, the people reading them, and importing from another reader."
weight = 2
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

Everything pressbox reads comes from `services.pressbox`. There is no way to add
a feed or a user from a client: change the configuration and rebuild.

## Feeds

A feed is a name and a URL, or an attribute set when it needs more:

```nix
{
  services.pressbox = {
    refreshInterval = 1800; # seconds, per feed

    feeds = {
      lwn = "https://lwn.net/headlines/rss"; # shorthand for { url = ...; }
      nixos = {
        url = "https://nixos.org/blog/announcements-rss.xml";
        title = "NixOS"; # instead of the title the feed gives
        tags = [ "nix" ]; # clients can filter by tag
        refreshInterval = 3600; # this feed only
      };
    };
  };
}
```

Feed names (the attribute names) may contain letters, digits, `-` and `_`.
RSS, Atom and JSON Feed all work, podcasts included.

Some feeds carry only a summary or the first paragraph. Set `fullText = true` on
those, and pressbox fetches each new item's page and keeps its main content,
without navigation, ads or comments. Clients show it in place of the feed's
text, and search covers it.

Removing a feed deletes its items, except starred ones: the feed stays under
"removed" in the clients until they are unstarred. Adding it back resumes it.

### Moving from another reader

Export OPML from your old reader and convert it to Nix:

```sh
pressboxctl opml-to-nix subscriptions.opml > feeds.nix
```

```nix
{
  services.pressbox.feeds = import ./feeds.nix;
}
```

To add a site whose feed URL you don't know, `pressboxctl discover https://example.org`
finds its feeds and prints them as Nix to paste in.

## Users

Without `users`, there is a single user named `default`, who is an admin. For a
household or friends, declare users. Everyone gets the shared `feeds` plus their
own, with their own read and starred state, devices and Up Next:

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

Nobody sees another user's feeds or state, and a URL several people follow is
fetched once. Users come only from the configuration; nobody signs up. When you
first declare users, the existing data goes to the first admin, and removing a
user deletes their devices and state.

## Other settings

The defaults suit most servers. The ones you are most likely to change:

| Option | Default | |
| ----------------- | ------- | --------------------------------------------------- |
| `refreshInterval` | `1800` | Seconds between fetches of each feed, 60–86400 |
| `maxItemsPerFeed` | `500` | Items kept per feed; starred ones are never removed |
| `maxAgeDays` | `null` | Also remove items older than this |
| `backup.keep` | `14` | Daily backups to keep |

Every option, and how feeds are fetched, is in the
[server reference](@/reference/server.md).

Rebuild, and `sudo pressboxctl status` lists the feeds and any that fail. Next,
pair your first device.
