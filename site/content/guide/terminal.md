+++
title = "Terminal client"
description = "pressbox, the terminal reader, through Home Manager or as a Nix package."
weight = 4
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

`pressbox` is a reader for the terminal: feeds, the item list and the article,
with podcasts played in [mpv](https://mpv.io).

{{ <screenshot name="tui" alt="The pressbox terminal client reading an article" caption="pressbox in a terminal: feeds, items and the reader." /> }}

## Install

### With Home Manager

Import `inputs.pressbox.homeManagerModules.default` and point it at your
server:

```nix
{ inputs, ... }:
{
  imports = [ inputs.pressbox.homeManagerModules.default ];

  programs.pressbox = {
    enable = true;
    server = "https://pressbox.your-tailnet.ts.net";
  };
}
```

This installs `pressbox` and writes `~/.config/pressbox/client.json`. The same
module installs the [desktop client](@/guide/desktop.md) with
`desktop.enable = true`; `tui.enable = false` leaves the terminal one out.

| Option | Default | |
| ----------------- | ----------------------- | ------------------------------------------------------------- |
| `server` | `http://127.0.0.1:8470` | The server's URL |
| `player` | `null` | The mpv to play podcasts with; `mpv` from the `PATH` if unset |
| `tokenFile` | `null` | Read the token from here instead of pairing |
| `tui.enable` | `true` | Install `pressbox` |
| `desktop.enable` | `false` | Install `pressbox-iced` |

### Without Home Manager

The client is also a
[nix-wrapper-modules](https://github.com/nix-community/nix-wrapper-modules)
wrapper, with the server built into the package:

```nix
{ inputs, pkgs, lib, ... }:
{
  environment.systemPackages = [
    (inputs.pressbox.wrappers.pressbox.wrap {
      inherit pkgs;
      server = "https://pressbox.your-tailnet.ts.net";
      player = lib.getExe pkgs.mpv; # optional
    })
  ];
}
```

The wrapper sets `PRESSBOX_SERVER`, which the client reads before
`client.json`. `--server URL` on the command line overrides both.

## Pair it

```sh
pressbox pair
```

It shows a code; approve it on the server with
`sudo pressboxctl approve CODE` (see [pairing](@/guide/pairing.md)). The token
is saved to `$XDG_STATE_HOME/pressbox/token`, where the desktop client and
Birdland's bar look too, so pairing one pairs them all on that machine.

## Use it

Run `pressbox`. `Enter` opens a feed, then an item; `Esc` goes back.

| Key | Action |
| --------------------- | --------------------------------------------- |
| `j` `k` / arrows | Move (scrolls in the reader) |
| `Enter` / `l` / `Tab` | Open feed → item list → reader |
| `Esc` / `h` | Back (clears a search first) |
| `/` | Search titles and text, including read items |
| `m` | Toggle read |
| `s` | Toggle star |
| `o` | Open in browser (marks read) |
| `A` | Mark the selected feed (or all feeds) read |
| `M` | Mark the selected item and all below it read |
| `u` | Cycle unread / all / read items |
| `r` / `R` | Reload from server / ask server to refetch |
| `D` | Devices signed in, and signing them out |
| `F` | Ask for a feed, and the ones asked for |
| `q` | Quit |

The list follows the server: new items, and what you read, star or queue on
another device, show up within a second or so. An item read elsewhere stays in an
unread list until you reload it, so nothing moves under you.

`F` asks for a feed by its address or its site's. Feeds are declared on the
server, so whoever runs it adds the feed; they see the request with
`pressboxctl requests`.

### Podcasts

Episodes are marked `♪` in the list, `◐` once started and `▶` while playing.
Audio plays in the background, and video in mpv's window. The position is saved
on the server as you listen, so any client resumes where you stopped, and an
episode played to the end is marked read.

| Key | Action |
| ----------- | ---------------------------------------------- |
| `p` | Play the episode (or pause / resume it) |
| `V` | Play the episode's video |
| `x` | Stop playing (saves where you were) |
| `,` / `.` | Back 10s / forward 30s |
| `[` / `]` | Previous / next chapter |
| `-` / `+` | Slower / faster |
| `t` | Show the episode's transcript (in the reader) |
| `a` | Add the episode to Up Next, or take it out |
| `n` | Play the episode next (first in Up Next) |
| `J` / `K` | Move the episode down / up (in Up Next) |

Up Next, under Starred in the feed list, is the queue of episodes to play next.
It is kept on the server, so every client shares it.

## In Birdland's bar

[Birdland](https://github.com/red-oxide/birdland)'s bar has a `feeds` module
with the unread count. Clicking it opens `pressbox` in your terminal, and new
items send a notification. It reads the same `client.json` and token, so pairing
the terminal client is all it needs:

```nix
{
  programs.birdland.bullpen.layout.right = [ "feeds" "clock" ];
}
```

With the wrapper instead of Home Manager, also set
`environment.sessionVariables.PRESSBOX_SERVER`, since the bar reads the server
from its own environment.
