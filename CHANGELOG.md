<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

# Changelog

All notable changes to pressbox. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions are
[calendar versions](https://calver.org/), `YY.MINOR.PATCH`: the year of the
release, then a count of that year's releases and a count of fixes to each, both
starting at 0 (26.0.0, then 26.0.1 for a fix, 26.1.0, and 27.0.0 in January).
They say when, not how much changed; read the entries for that. The server,
`pressboxctl` and the clients in this repository share one version; the HTTP API
has its own (the `v1` in `/api/v1`), which only changes on an incompatible
change. The Apple and Android apps,
[pressbox-darwin](https://github.com/red-oxide/pressbox-darwin) and
[pressbox-android](https://github.com/red-oxide/pressbox-android), have their
own releases.

## [Unreleased]

### Security

- Connections that stop halfway through a request, never make one, or don't read
  their answer are closed after a minute or two, and there can be 512 at once.
  They used to stay open for good, so anyone who could reach the port could use
  up pressboxd's connections and keep everyone else out. A connection to
  `/events` stays open as before.

- A feed on a public server can no longer redirect pressboxd to a private
  address or to the machine it runs on. Feeds that are themselves on the local
  network still may, and so may any feed with `fetchPrivateAddresses = true`.

- A feed title made of very many `<` no longer keeps pressboxd busy for hours,
  which held up every other feed. Titles are cut at 4096 bytes.

- Updated ammonia, html2text, zbus and zvariant for their security advisories.
  None is known to have affected pressbox.

## [26.1.0] - 2026-12-20

### Upgrading

- Take a backup first, with `sudo pressboxctl backup`. The database is upgraded
  when the new pressboxd first starts, and 26.0.0 can't open it after that, so
  going back means restoring the backup (see `docs/server.md`).

- Flakes using pressbox should drop any `pressbox.inputs.*.follows`: its inputs
  are pinned with tack now, so there is nothing to follow (see Project).

- Articles, chapters and transcripts on the server's own addresses, public ones
  included, are no longer fetched. If a feed links to pages on the same machine,
  set `fetchPrivateAddresses = true`.

- Listing or denying pairing requests over the API takes an admin. Everyone can
  still approve a code they know, and `pressboxctl` works as before.

### Docs

- Running the server without NixOS, in `docs/manual.md`: every `pressbox.toml`
  key, the container image, and a systemd unit, with the files to copy in
  `contrib/`.

- How to restore a backup, in `docs/server.md`: stopping the service, swapping
  the database, and what changes when it starts on the restored copy.

### Server

- `GET /api/v1/events` tells connected clients when something changes, with their
  unread counts, as server-sent events. They no longer have to poll.

- `GET /api/v1/changes` says what changed for a user since an earlier call: new,
  updated and removed items, read, starred and position changes, and Up Next. A
  client with its own copy no longer has to fetch its lists again.

- Read, starred, position, queue and read-all writes take an optional `at`, when the change
  was made. One older than what the server has is ignored, so a client coming
  back online doesn't undo newer changes.

- A container image, `ghcr.io/red-oxide/pressbox`, for x86_64 and aarch64, with
  `pressboxd` and `pressboxctl`. It is built with Nix, runs as a user other than
  root, and is published with each release. `contrib/` has a Quadlet and a
  compose file for it.

- pressboxd can take its own backups: a `[backup]` section with `schedule`
  (`hourly`, `daily` or `weekly`) and `keep`. The NixOS module still uses a
  systemd timer. A backup cut short no longer leaves a broken file that looks
  like a good one.

- Feeds with a WebSub hub arrive within seconds, and are fetched less often, if
  the internet can reach the server: set `publicUrl` (`public_url`). Hubs call
  `/websub/`, which needs no token.

- `GET /api/v1/images/{id}` has feed and episode artwork scaled down to 200 or 600
  pixels, fetched once and kept in the cache directory, so clients don't download
  full-size artwork from every podcast's host. A feed's and an episode's
  `image_id` are its ids.

- Apps can ask for feeds, with `/api/v1/feed-requests`. `pressboxctl requests`
  prints them as configuration to paste, and a request goes away once its feed is
  added.

- `GET /api/v1/devices` lists where a user is signed in, and
  `DELETE /api/v1/devices/{name}` signs a device out: their own, or anyone's for
  admins. Only `pressboxctl` could before.

- `pressboxctl status` lists feeds whose server says they moved for good, with the
  address to change them to, and feeds that are gone (HTTP 410), which are now
  only tried once a day. The API has the new address as a feed's `moved_to`.

- An item with no id, link or title keeps the id it is first given. It got a
  random one on every fetch, so it kept coming back as a new unread item.

- An episode with an absurd duration no longer keeps its whole feed from being
  read (feed-rs 3.1.0). That also ends the use of chrono, which is unmaintained.

- `pressboxctl opml-to-toml` and `pressboxctl discover --toml` print feeds for
  `pressbox.toml`, and the OPML commands read standard input with `-`.

- `tokenUser` (`token_user`) picks the user the static token signs in as, so it
  can be shared without admin rights; unset, it is still the first admin, and
  a name that isn't a user fails the configuration check. `pairing = false`
  turns off new pairing requests: `POST /api/v1/pair` answers 403 "pairing is
  turned off on this server", and devices get in with `pressboxctl add-device`
  or the static token.

- An OpenAPI 3.1 description of the HTTP API, built from the routes and the
  `pressbox-api` types, served at `GET /api/v1/openapi.json` (no token needed)
  and checked in as `docs/openapi.json`, so the Swift and Kotlin clients can be
  generated or tested against it. A test fails when the checked-in copy falls
  behind the API; `just openapi` rewrites it.

- Error responses and the pending answer from `GET /api/v1/pair/{poll_id}` have
  types in `pressbox-api` (`ErrorResponse`, `PairPending`). Their JSON is
  unchanged.

- `fullText` works under the NixOS module again. The service's sandbox had no
  netlink, so pressboxd couldn't list the machine's own addresses and refused
  every article page (and chapters file and transcript) on a public address,
  logging it as "not a public address". The module now allows `AF_NETLINK`,
  articles that failed before are tried once more on upgrade, and a refusal
  says why: not public, one of the machine's own addresses, or unchecked
  because those couldn't be listed.

### Clients

- Lists in the desktop and terminal clients follow the server: new items, and
  what you read, star or queue on another device, show up within a second or so.
  They ask only for what changed instead of loading everything again.

- Both clients list the devices signed in and sign them out (`D` in the terminal,
  Devices in the sidebar), and ask for feeds by their address (`F`, Ask for a
  feed).

- The desktop and terminal clients show the server's own error message, such as
  "pairing is turned off on this server", instead of only the HTTP status. When
  pairing is off, they point to `pressboxctl add-device`.

### Desktop client

- Shows feeds' and episodes' artwork, from the server rather than the feeds' own
  hosts. The system's media controls get it as a file.

- Signing out revokes the token on the server, not only here, and saves where the
  episode playing was stopped.

- `PRESSBOX_SERVER` and `PRESSBOX_TOKEN_FILE` override `client.json`, as they
  already did for the terminal client.

### Project

- The parsers for feeds, chapters and transcripts are fuzzed every night, and on
  pull requests that touch them (`just fuzz`).

- Dependabot opens a weekly pull request that updates `Cargo.lock`, as it does
  for GitHub Actions.

- `just demo` (`demo/demo.py`) runs pressboxd against made-up feeds (news, a
  blog and a podcast with chapters and a transcript), with a throwaway database
  and the static token `demo-token`, so screenshots and client testing show no
  one's real subscriptions.

- A website at [pressbox.red-oxide.org](https://pressbox.red-oxide.org), built
  from `site/` with Zola and the rivet theme: a guide from installing the server
  to setting up each client, and reference pages rendered from `docs/`.
  `just site-serve` previews it.

- Screenshots of the desktop and terminal clients on the website, in Birdland
  and Birdland Light to follow the reader's color scheme.

- Screenshots of the Android app's item list and player in the Android guide,
  light and dark.

- Screenshots of the iPhone app in the iPhone and pairing guides, light and
  dark: the item list, the player and a pairing code.

- devfmt only formats Nix, shell, just, TOML, Markdown, JSON and YAML unless
  told otherwise, so `nix/treefmt.nix` turns on Rust.

- Both clients are
  [nix-wrapper-modules](https://github.com/nix-community/nix-wrapper-modules)
  wrappers (`wrappers.pressbox`, `wrappers.pressbox-iced`, and
  `wrapperModules.*`), with the Home Manager module's settings baked in, for
  using them without Home Manager. The terminal client's `player` takes a store
  path, such as `lib.getExe pkgs.mpv`.

- Nix inputs are pinned with [tack](https://github.com/manic-systems/tack) in
  `.tack/` instead of flake inputs, and `flake.lock` is gone. pressbox builds
  with its own nixpkgs, which the red-oxide Cachix cache has builds for. A daily
  `update-pins` workflow (`tack update`) replaces `update-flake-lock`.

### Security

- Pairing: the per-client limit on waiting requests counts an IPv6 /64 as one
  client, as a single machine usually has a whole /64 and could otherwise take
  every slot and keep anyone else from pairing.

- Pairing: only admins can list the waiting requests
  (`GET /api/v1/pairings`, and `pressbox approve` without a code); anyone else
  gets a 403. The list has each request's code, so one user could approve
  another's new device into their own account. Approving a code you know works
  as before.

- Pairing: only admins can deny a waiting request, so one user can't turn away
  another's new devices.

- `DELETE /api/v1/me` revokes the token it is sent with, so a client can sign
  itself out without `pressboxctl revoke`.

- Article pages, chapters and transcripts are no longer fetched from the
  server's own addresses (a public one included), nor from 6to4 addresses that
  carry a private IPv4 address, Teredo, site-local or local-use NAT64 ones.

- A chapters or transcript file that can't be fetched or read isn't fetched
  again for 15 minutes, however often it is asked for, and requests for the same
  file that arrive together share one fetch.

- Searches are limited to 16 words and 500 characters.

- The control socket is bound in a private staging directory and moved into
  place, so it never exists at its path with permissions looser than `0600`,
  whatever the umask.

- serde_json 1.0.157, for RUSTSEC-2026-0649 (deserializing a `RawValue` from
  a map skipped JSON validation).

- serde 1.0.230 and owned_ttf_parser 0.25.3 (with ab_glyph 0.2.33, which
  builds against it), replacing yanked releases.

- CI pins its GitHub Actions to commits, and Dependabot keeps the pins current.

## [26.0.0] - 2026-11-17

The first release.

- The logo's home plate is filled rather than outlined, matching the
  pressbox-darwin and pressbox-android app icons. It is also pressbox-iced's
  icon on Linux.

### Server

- pressboxd: feeds and users declared in NixOS (`services.pressbox`), with
  shared feeds plus each user's own, and fully separate read and starred state
  per user. RSS 0.9x/1.0/2.0, Atom and JSON Feed, with conditional requests,
  backoff and sanitized HTML.

- Full articles: `fullText = true` on a feed fetches each new item's page and
  keeps its main content, for feeds that only carry a summary.

- Retention by count (`maxItemsPerFeed`) and age (`maxAgeDays`); starred items
  are always kept.

- Full-text search (SQLite FTS5).

- Devices pair with a short code that a signed-in device or `pressboxctl`
  approves; admins can approve for anyone. Pairing requests are limited per
  client address, with `behindProxy` for reverse proxies.

- HTTP API under `/api/v1`, including `GET /api/v1/version` without a token.

- systemd integration: notify and watchdog, socket activation, credentials,
  journald logging, and a backup timer.

- `pressboxctl`: status, users, devices, pairing, refresh, backups, OPML export,
  `opml-to-nix`, and `discover` to find a site's feeds.

- A feed keeps its artwork and medium when it answers 304 Not Modified. They
  were cleared, so feeds that honour their ETag or Last-Modified lost their
  artwork after the first fetch with nothing new; the upgrade fetches feeds with
  no artwork in full once to get it back. An RSS feed whose items the two
  parsers count differently keeps its channel artwork and medium too.

- Podcasts (Podcasting 2.0). Items carry their audio and video as `media`: the
  RSS `<enclosure>` (or Atom enclosure link, or JSON Feed attachment), any
  `podcast:alternateEnclosure`s (video, other bitrates, HLS), and the episode's
  duration, artwork, season and episode, `podcast:chapters` and
  `podcast:transcript`s. Feeds carry their artwork and `podcast:medium`.

- Each user's playback position is kept per item:
  `PUT /api/v1/items/{id}/position`, returned as `position`. Item lists take
  `media` and `in_progress` filters.

- `GET /api/v1/items/{id}/chapters` and `/transcript` read an episode's chapters
  file and best transcript (JSON, WebVTT, SRT, HTML or text) into one JSON shape
  each, so clients don't parse them; files are kept for a week.

- An Up Next queue per user: `GET /api/v1/queue` lists the episodes to play
  next, and `PUT /api/v1/queue` replaces it with a list of ids, which is how
  clients add, remove and reorder. Marking an item read takes it out, and queued
  episodes are kept from pruning. Database migration 9 adds the table.

- Database migration 7 adds the columns and a table for those files, and 8
  fetches every feed in full once, so episodes stored before the upgrade get
  their media.

- Item lists page by cursor: `GET /api/v1/items` takes `cursor` and returns
  `next_cursor`, which stays fast deep into a list (a page after 4,900 items:
  7.6 ms to 0.3 ms). `offset`/`next_offset` still work for older clients.

- API responses are compressed (gzip, brotli) when the client accepts it.

- Feed parsing, sanitizing and database work run off the async runtime, so a
  large feed or a long write no longer holds up API requests.

- Full articles are fetched in the background, at most four feeds at once,
  instead of holding a feed-polling slot until every page has loaded.

- Feed and article bodies are cut off at their size limit as they download, even
  without a `Content-Length`.

- Entries unchanged since the last fetch are no longer re-sanitized (a new
  database column records each one's digest as sent), and per-feed pruning only
  runs when something was added or `maxAgeDays` is set.

- `POST /api/v1/items/read-all` marks a whole list read in one request (any
  filters, search included), or only from a given item down.

- A socket from systemd that isn't a TCP stream (`ListenDatagram=`, say) is
  refused at startup with a clear message, instead of failing on the first
  connection.

- Feeds report `episodes` and `unread_episodes`: how many of their items, in all
  and unread, are podcast episodes (have media). Clients use them to show
  podcasts, news or both.

- Titles keep text that only looks like a tag. Every `<...>` was removed, so
  "Why Vec<T> beats LinkedList<T>" was stored as "Why Vec beats LinkedList" and
  "a < b and c > d" as "a d". Atom titles now follow their `type`, JSON Feed
  titles are kept as written, and RSS titles (and chapter and enclosure titles)
  lose only lowercase HTML tags such as `<b>` or `<em>`. Items stored before
  this release are corrected on the first fetch after upgrading.

- An item's `url` and a feed's `site_url` are absolute `http(s)` URLs or left
  out, as media URLs already were. A feed could put `javascript:` or `file:`
  links there, which clients pass to the browser or `xdg-open`.

- A feed that lists more entries than `maxItemsPerFeed` (a long-running podcast,
  say) no longer has the older ones stored, counted as new and pruned again on
  every fetch. They also showed as unread for a moment each time.

- Giving a feed a new id in the configuration (same URL) renames it. It used to
  add the new id and keep the old one as a removed feed while it had starred
  items, which were then listed twice.

- The URLs feeds supply (article pages for `fullText`, podcast chapters and
  transcripts) are only fetched from public addresses, by name, by address or
  after a redirect, so a feed cannot make pressboxd send requests to the machine
  it runs on or to the local network. `fetchPrivateAddresses = true`
  (`fetch_private_addresses` in `pressbox.toml`) lifts this for feeds on your
  own network. Feeds themselves are still fetched from wherever their `url`
  says.

- A feed whose entries cannot be stored (a full disk, say) backs off like any
  failing feed, with the reason as its error. It used to stay due, so its server
  was asked again every second for as long as storing failed. If not even that
  can be recorded, the scheduler waits a minute before trying again.

- `POST /api/v1/refresh` and `pressboxctl refresh` leave alone feeds fetched
  within the last minute, and failing feeds fetched within the last ten, so a
  client that refreshes often (or a failing feed that asked for a pause with
  `Retry-After`) does not have every feed fetched again each time.

- The transcript served for an episode is one in the show's language when there
  is one, rather than the best format in any language. A `podcast:transcript`
  without a `language` gets the channel's as its `lang`, as the specification
  says, and those are listed first.

### Desktop client

- Up Next: the server's queue in the sidebar, Add to Up Next and Play next on
  episodes (`a`, `n`), ↑ and ↓ (`J`, `K`) to reorder, and the next episode
  starts when one ends.

- Plays podcasts with GStreamer: audio in the background, video above the
  article, with a player bar (progress, chapters, skip, speed without pitch
  change), clickable chapters and a transcript that follows playback. Positions
  sync with the server and episodes played to the end are marked read. Appears
  in the system's media controls (MPRIS, macOS Now Playing). The Nix package
  carries the GStreamer plugins it needs.

- `pressbox-iced`, a desktop reader built with iced 0.14 (`clients/iced`):
  sources with unread counts (unread, all, starred, tags, feeds), the item list
  with search and paging, and the article with star, read/unread and open in
  browser. Pairs itself, or uses the TUI's `client.json` and token; can approve
  other devices. Birdland colors, following the system's light or dark mode.
  Packaged with a desktop entry; Home Manager installs it with
  `programs.pressbox.desktop.enable`.

- A server address that isn't one (`http://bad host`) is reported when you press
  Pair.

- Saving a token over an existing token file closes it to other users (mode
  0600); the mode was only set when the file was created. The same goes for
  `pressbox pair` in the terminal client.

### Terminal client

- `pressbox`, a terminal reader (ratatui).

- Up Next, a row under Starred that lists the server's queue: `a` adds an
  episode or takes it out, `n` plays it next, `J`/`K` reorder, and the next
  episode starts when one ends.

- Plays podcasts in mpv: `p` plays or pauses, `V` plays the video, `x` stops,
  `,`/`.` seek, `[`/`]` move between chapters and `-`/`+` change the speed. The
  position syncs with the server, so playback resumes on any client, and an
  episode played to the end is marked read. The reader lists chapters and `t`
  shows the transcript. `client.json` (and Home Manager) can set the `player`.

- Pages by cursor, falling back to offsets with an older server; asks for gzip
  responses. Loading more items no longer repeats the first page.

- `M` marks the selected item and every item below it read, including ones not
  loaded yet.

- `u` cycles unread, all and read items, so read posts can be listed on their
  own.

- mpv's control socket is made in `$XDG_RUNTIME_DIR`, which only you can reach,
  instead of the shared temporary directory (still the fallback when it is
  unset).

### Project

- Licenses: server AGPL-3.0-only, clients GPL-3.0-only, logo CC-BY-SA-4.0; REUSE
  compliant.

- Checks: NixOS and Home Manager module tests, a NixOS VM test, treefmt and
  reuse lint; `cargo deny` in CI.

- `SECURITY.md`: how to report a vulnerability privately, and what's in scope.

- `just release` makes a release from a clean, pushed master: it checks that the
  changelog entry for `version` in `Cargo.toml` is dated, runs `just verify`,
  tags and pushes `vX.Y.Z`, and publishes the GitHub release with the entry as
  its notes.

[26.0.0]: https://github.com/red-oxide/pressbox/releases/tag/v26.0.0
[26.1.0]: https://github.com/red-oxide/pressbox/releases/tag/v26.1.0
[unreleased]: https://github.com/red-oxide/pressbox/compare/v26.1.0...HEAD
