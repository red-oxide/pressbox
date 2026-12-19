+++
title = "pressbox"
description = "A self-hosted feed reader whose feeds and users are declared in NixOS or a TOML file, with terminal, desktop, iPhone and Android clients."
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

A self-hosted RSS, Atom and JSON Feed reader. You declare your feeds, and the
people reading them, in your NixOS configuration, or in a TOML file for the
container image. A small Rust server fetches them, and every client shares the same read and starred state, podcast
positions and Up Next queue through its API:

- **pressbox**, a terminal reader, and **pressbox-iced**, a desktop app, for
  Linux
- an **iPhone app** and an **Android app**
- the unread count in [Birdland](https://github.com/red-oxide/birdland)'s bar

Each client is paired with a short code that you approve on the server or from a
client that is already paired. There is no sign-up page, no password and no
shared secret.

{{ <screenshot name="desktop" alt="pressbox-iced showing feeds, an item list and an article" caption="pressbox-iced, the desktop client." /> }}

> [!NOTE]
> pressbox is in its early days. Expect rough edges, and configuration and
> behavior that may change between versions.

## Get started

The [guide](@/guide/_index.md) goes from an empty host to reading on every
client: [install the server](@/guide/install.md),
[declare feeds and users](@/guide/configure.md),
[pair a device](@/guide/pairing.md), then set up the
[terminal](@/guide/terminal.md), [desktop](@/guide/desktop.md),
[iPhone](@/guide/iphone.md) and [Android](@/guide/android.md) clients.

The [reference](@/reference/_index.md) has every server option, the
`pressboxctl` commands and the HTTP API.

The source is at
[github.com/red-oxide/pressbox](https://github.com/red-oxide/pressbox), with the
apps in [pressbox-darwin](https://github.com/red-oxide/pressbox-darwin) and
[pressbox-android](https://github.com/red-oxide/pressbox-android).
