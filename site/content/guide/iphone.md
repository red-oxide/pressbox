+++
title = "iPhone app"
description = "pressbox-darwin, the iPhone app, with widgets, Siri and downloads."
weight = 6
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

The iPhone app, from [pressbox-darwin](https://github.com/red-oxide/pressbox-darwin),
reads from the same server and shares read and starred state, podcast positions
and Up Next with the other clients.

{{ <screenshot name="iphone-items" alt="The iPhone app's item list" caption="The item list on iPhone." phone={true} /> }}

## Requirements

- iOS 27 or later, on an iPhone. iPad and Mac apps are planned.
- The server over HTTPS (see [making it reachable](@/guide/install.md#make-it-reachable)).
  iOS only allows plain HTTP to addresses on the local network.

## Install

The app isn't in the App Store yet. Build it with Xcode 27 or later on a Mac:

```sh
git clone https://github.com/red-oxide/pressbox-darwin
cd pressbox-darwin
nix develop    # provides XcodeGen; or: brew install xcodegen
just open      # generates Pressbox.xcodeproj and opens it
```

Set your team under Signing & Capabilities, pick your iPhone, and run it.

## Pair it

On first launch, enter the server's address and tap "Pair this device". Approve
the code it shows with `sudo pressboxctl approve CODE`, or from another client
(see [pairing](@/guide/pairing.md)).

## Use it

Settings has:

- **Approve a device**, for pairing other clients from your phone. Admins can
  approve a device for another user.
- **Require Face ID**, which locks the app whenever it goes to the background.
- **Mark as read when scrolled past**, off by default.
- **Unread count on app icon**, kept current by background refresh.
- **Downloads**: Wi-Fi only (the default) or Wi-Fi and cellular, the space
  used, and removing everything.

Opened articles, and the content of up to 30 unread items per refresh, are kept
for reading offline.

### Podcasts

An episode's bottom bar has Play, Up Next, Download, and More (video, chapters,
transcript). While one plays, a bar sits above every screen's controls; tap it
for the full player, with the scrubber, skip buttons, chapters, speed, a sleep
timer, AirPlay and the transcript. Audio keeps playing in the background, with
the Lock Screen and Control Center controls.

{{ <screenshot name="iphone-player" alt="The iPhone app's full-screen player" caption="The player, with chapters and the transcript." phone={true} /> }}

The 10 newest unread episodes download by themselves to play without a
connection, and any episode can be downloaded from its bottom bar. A download is
removed once its episode is finished or read, on any client.

### Widgets, Siri and Shortcuts

- **Widgets**: Unread (the count and the newest items, also on the Lock Screen)
  and Up Next (the episode playing, with a play/pause button).
- **Siri and Shortcuts**: "Play or pause pressbox", "Play Up Next in pressbox",
  "Skip forward in pressbox" and the like, with no setup. The Action button can
  run them, and Control Center has a play/pause control.
