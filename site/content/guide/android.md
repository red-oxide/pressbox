+++
title = "Android app"
description = "pressbox-android, for phones and tablets."
weight = 7
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

The Android app, from
[pressbox-android](https://github.com/red-oxide/pressbox-android), reads from
the same server and shares read and starred state, podcast positions and Up Next
with the other clients. On a tablet or a wide window the lists and the article
sit side by side.

{{ <screenshot name="android-items" alt="The Android app's item list" caption="The item list on Android." phone={true} /> }}

## Requirements

- Android 12 (API 31) or later.
- A server the phone can reach. HTTPS is best (see
  [making it reachable](@/guide/install.md#make-it-reachable)); plain HTTP
  works, and the app warns when an HTTP address isn't on the local network or a
  tailnet.

## Install

The app isn't in an app store yet. Build the APK and install it on a phone
connected with USB debugging:

```sh
git clone https://github.com/red-oxide/pressbox-android
cd pressbox-android
nix develop    # JDK 17, the Android SDK and adb; or use Android Studio
just install   # builds the debug APK and installs it on the connected phone
```

`just build` builds the APK without installing it, to
`app/build/outputs/apk/debug`. CI keeps each build's APK as a workflow artifact
too.

## Pair it

On first launch, enter the server's address and tap "Pair this device". Approve
the code it shows with `sudo pressboxctl approve CODE`, or from another client
(see [pairing](@/guide/pairing.md)). "Use a token instead" takes a token from
`sudo pressboxctl add-device`.

## Use it

The feed list has All items, Starred, Up Next, your tags and feeds, each with
its unread count. In an item list, swipe right to toggle read and left to toggle
the star. Every screen keeps its controls in a bottom bar, within reach of your
thumb.

Settings has:

- **Approve a device**, for pairing other clients from your phone. Admins can
  approve a device for another user.
- **Require unlock**, which asks for your fingerprint, face or screen lock
  whenever the app comes back, and hides its content from the recent apps
  screen.
- **Mark as read when scrolled past**, off by default.
- **Unread count on app icon**, a silent notification that launchers show as a
  badge.

Opened articles, and the content of up to 30 unread items per refresh, are kept
for reading offline.

### Podcasts

An episode's article has Play (or "Resume from 12:34"), Video, chapters and the
transcript. Episodes keep playing with the screen off or the app closed, with
the notification, lock screen, headphone and Bluetooth controls. While one
plays, a bar sits along the bottom; tap it for the full player.

{{ <screenshot name="android-player" alt="The Android app's full-screen player" caption="The player on Android." phone={true} /> }}

Hold an episode in a list for Play next, Play last or Remove from Up Next. When
an episode ends, the first one in Up Next starts.
