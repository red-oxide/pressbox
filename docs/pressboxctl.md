<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

## pressboxctl

Runs as root on the server and talks to pressboxd over
`/run/pressbox/control.sock`, which only root and the service can open
(`--socket` or `PRESSBOX_CONTROL_SOCKET` names another). With the container
image, run it inside: `podman exec pressbox pressboxctl status`.

| Command | What it does |
| --------------------------------------- | ---------------------------------------------------------- |
| `status` | Feeds (failing, removed, moved, gone), items, users, devices, pairings |
| `users` | Users, admins, and their feed and device counts |
| `pairings` | Pending pairing requests |
| `approve CODE [--user U]` / `deny CODE` | Answer one |
| `devices [--user U]` | Paired devices, their users, when each was last seen |
| `revoke NAME` | Revoke a device's token |
| `add-device NAME [--user U]` | Create a device and print its token |
| `requests [--toml]` | Feeds people asked for in their apps, as Nix or TOML to add |
| `dismiss ID` | Turn one of those down |
| `backup [--keep N]` | Back up now (scheduled backups are daily by default) |
| `refresh` | Fetch every feed now (except ones fetched a moment ago) |
| `opml-export [--user U]` | Print a user's feeds as OPML |
| `opml-to-nix FILE` | Convert OPML to a `feeds` attrset (offline) |
| `opml-to-toml FILE` | Convert OPML to tables for `pressbox.toml` (offline) |
| `discover [--toml] URL` | Find a site's feeds and print them as Nix or TOML (no root needed) |

`--user` is required when there is more than one user. `FILE` can be `-` for
standard input.
