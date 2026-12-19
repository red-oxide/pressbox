+++
title = "Desktop client"
description = "pressbox-iced, a desktop app with a podcast player."
weight = 5
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

`pressbox-iced` is a desktop app with three panes: sources (Unread, All items,
Starred, Up Next, tags and feeds), the item list with search, and the article.
It follows the system's light or dark mode.

{{ <screenshot name="desktop" alt="pressbox-iced showing feeds, an item list and an article" caption="pressbox-iced with an article open." /> }}

## Install

### With Home Manager

Turn on the desktop client in the same module as the
[terminal client](@/guide/terminal.md):

```nix
{ inputs, ... }:
{
  imports = [ inputs.pressbox.homeManagerModules.default ];

  programs.pressbox = {
    enable = true;
    server = "https://pressbox.your-tailnet.ts.net";
    desktop.enable = true;
    tui.enable = false; # if you only want the desktop app
  };
}
```

### Without Home Manager

```nix
{ inputs, pkgs, ... }:
{
  environment.systemPackages = [
    (inputs.pressbox.wrappers.pressbox-iced.wrap {
      inherit pkgs;
      server = "https://pressbox.your-tailnet.ts.net";
    })
  ];
}
```

Its desktop entry is named "pressbox", and its Wayland app ID is
`pressbox-iced`, for window rules.

## Pair it

On a machine that isn't paired yet, the app asks for the server and a name for
the device, then shows a code. Approve it
with `sudo pressboxctl approve CODE` or from another client (see
[pairing](@/guide/pairing.md)), and the app carries on by itself.

{{ <screenshot name="desktop-pairing" alt="pressbox-iced showing a pairing code" caption="Pairing the desktop app." /> }}

The token is saved where the terminal client looks, so if `pressbox` is already
paired on this machine, the desktop app is too. The sidebar can approve other
devices' codes, ask the server to refetch every feed, and sign out.

## Use it

Opening an item marks it read.

| Key | Action |
| ------------- | ------------------------------------------- |
| `j` / `↓` | Next item |
| `k` / `↑` | Previous item |
| `s` | Toggle star |
| `m` | Toggle read |
| `o` | Open in browser |
| `p` / `Space` | Play the episode (or pause / resume it) |
| `V` | Watch the episode's video |
| `x` | Stop playing |
| `,` / `.` | Back 10s / forward 30s |
| `[` / `]` | Previous / next chapter |
| `t` | Show the transcript |
| `a` | Add the episode to Up Next, or take it out |
| `n` | Play the episode next (first in Up Next) |
| `J` / `K` | Move the episode later / earlier in Up Next |
| `Esc` | Dismiss a message |

The list follows the server: new items, and what you read, star or queue on
another device, show up within a second or so. An item read elsewhere stays in an
unread list until you reload it, so nothing moves under you.

At the bottom of the sidebar, Devices lists where you are signed in and signs
devices out, and Ask for a feed asks for one by its address or its site's.
Whoever runs the server sees the request with `pressboxctl requests`, and adds
the feed.

### Podcasts

An episode's article has Play, Watch video and Transcript buttons, and its
chapters. Audio plays in the background; video plays above the article. A bar
along the bottom has the episode and chapter, a progress slider, chapter and
skip buttons, and the speed. Clicking a chapter or a line of the transcript
jumps there.

{{ <screenshot name="desktop-podcast" alt="pressbox-iced playing a podcast episode with its transcript" caption="An episode playing, with its transcript." /> }}

The player shows up in the system's media controls (MPRIS), so media keys,
headphone buttons and Birdland's bar can play, pause and seek it. The position
is saved on the server, so any client resumes where you stopped.
